use std::path::Path;

use hares_input::DefaultsStore;

fn defaults_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python/hares/defaults")
}

// CSV filenames like "Air Conditioner.csv" normalize to
// "biquadratic_air_conditioner". Tests use that full normalized key.

#[test]
fn loads_hvac_csv_cooling_curves() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store.hvac_cooling_curves("Air Conditioner");
    assert!(
        curves.is_some(),
        "Air Conditioner cooling curves should load from CSV"
    );
    let set = curves.unwrap();
    assert!(
        set.variants.len() >= 4,
        "CSV has 7 speed variants (Single, Double×2, Variable×4), got {}",
        set.variants.len()
    );
    assert_eq!(set.variants[0].name, "Single_1");
}

#[test]
fn loads_hvac_csv_heating_curves() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store.hvac_heating_curves("ASHP Heater");
    assert!(
        curves.is_some(),
        "ASHP Heater heating curves should load from CSV"
    );
    let set = curves.unwrap();
    assert!(!set.variants.is_empty());
    assert_eq!(set.variants[0].name, "Single_1");
}

#[test]
fn csv_cap_t_coefficients_match_known_values() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store
        .hvac_cooling_curves("Air Conditioner")
        .expect("AC curves");
    let single = &curves.variants[0];
    // From the CSV: a_cap_t = 1.5509 for Single_1
    assert!(
        (single.cap_t.coeffs[0] - 1.5509).abs() < 1e-4,
        "a_cap_t should be 1.5509, got {}",
        single.cap_t.coeffs[0]
    );
}

/// The shipped `Single_1` capacity and EIR rows for `Air Conditioner` and
/// `Room AC` are bit-identical to the equipment layer's zero-I/O fallback
/// curve pairs, so the narrow single-speed typed emission preserves the
/// fallback's output exactly.
#[test]
fn single_speed_csv_rows_match_the_equipment_fallback_curves() {
    // The fallback constants in `hares-equipment/src/hvac/ac_config.rs`.
    const AC_CAPACITY: [f64; 6] = [1.5509, -0.07505, 0.0031, 0.0024, -0.00005, -0.00043];
    const AC_EIR: [f64; 6] = [-0.30428, 0.11805, -0.00342, -0.00626, 0.0007, -0.00047];
    const ROOM_AC_CAPACITY: [f64; 6] =
        [0.6405, 0.01568, 0.0004531, 0.001615, -0.0001825, 0.00006614];
    const ROOM_AC_EIR: [f64; 6] = [2.287, -0.1732, 0.004745, 0.01662, 0.000484, -0.001306];

    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    for (equipment, capacity, eir) in [
        ("Air Conditioner", AC_CAPACITY, AC_EIR),
        ("Room AC", ROOM_AC_CAPACITY, ROOM_AC_EIR),
    ] {
        let curves = store
            .hvac_cooling_curves(equipment)
            .unwrap_or_else(|| panic!("{equipment} cooling curves"));
        let single = curves
            .variants
            .iter()
            .find(|variant| variant.name == "Single_1")
            .unwrap_or_else(|| panic!("{equipment} Single_1 variant"));
        for (index, (csv, fallback)) in single.cap_t.coeffs.iter().zip(capacity.iter()).enumerate()
        {
            assert_eq!(
                csv.to_bits(),
                fallback.to_bits(),
                "{equipment} Single_1 capacity coefficient {index} must be bit-identical"
            );
        }
        for (index, (csv, fallback)) in single.eir_t.coeffs.iter().zip(eir.iter()).enumerate() {
            assert_eq!(
                csv.to_bits(),
                fallback.to_bits(),
                "{equipment} Single_1 EIR coefficient {index} must be bit-identical"
            );
        }
    }
}

#[test]
fn csv_temperature_bounds_parsed() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store
        .hvac_cooling_curves("Air Conditioner")
        .expect("AC curves");
    let single = &curves.variants[0];
    assert!((single.cap_t.x1_bounds.0 - 13.88).abs() < 1e-2, "min_Twb");
    assert!((single.cap_t.x1_bounds.1 - 23.88).abs() < 1e-2, "max_Twb");
    assert!((single.cap_t.x2_bounds.0 - 18.33).abs() < 1e-2, "min_Tdb");
    assert!((single.cap_t.x2_bounds.1 - 51.66).abs() < 1e-2, "max_Tdb");
}

#[test]
fn heating_csv_sentinel_bounds_sanitised_to_celsius() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store
        .hvac_heating_curves("ASHP Heater")
        .expect("heating curves");
    let single = &curves.variants[0];
    // The ASHP Heater CSV contains ±100 (°F sentinel) temperature bounds.
    // After load-time sanitisation, bounds must be the Celsius fallbacks
    // (-10, 50) for Twb and (-50, 60) for Tdb — never the raw ±100.
    assert!(
        single.cap_t.x1_bounds != (-100.0, 100.0),
        "sentinel Twb bounds must be replaced, got {:?}",
        single.cap_t.x1_bounds
    );
    assert!(
        single.cap_t.x2_bounds != (-100.0, 100.0),
        "sentinel Tdb bounds must be replaced, got {:?}",
        single.cap_t.x2_bounds
    );
    assert_eq!(single.cap_t.x1_bounds, (-10.0, 50.0));
    assert_eq!(single.cap_t.x2_bounds, (-50.0, 60.0));
}

#[test]
fn csv_eir_plr_coefficients_parsed() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store
        .hvac_cooling_curves("Air Conditioner")
        .expect("AC curves");
    let single = &curves.variants[0];
    // a_eir_plr = 0.93, b_eir_plr = 0.07, c_eir_plr = 0 for Single_1
    assert!((single.eir_plr[0] - 0.93).abs() < 1e-4);
    assert!((single.eir_plr[1] - 0.07).abs() < 1e-4);
    assert!((single.eir_plr[2] - 0.0).abs() < 1e-4);
}

#[test]
fn mshp_cooler_has_variable_speed_variants() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let curves = store.hvac_cooling_curves("MSHP Cooler");
    assert!(curves.is_some(), "MSHP Cooler should load");
    let set = curves.unwrap();
    assert!(
        set.variants.iter().any(|v| v.name.starts_with("Variable")),
        "MSHP Cooler should have Variable speed variants"
    );
}

#[test]
fn envelope_lut_loaded_in_defaults_store() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    assert!(
        store.envelope_lut().is_some(),
        "envelope LUT should be loaded"
    );
}

#[test]
fn heating_ashp_eir_coefficients_differ_from_cooling() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let heat = store.hvac_heating_curves("ASHP Heater").expect("heating");
    let cool = store.hvac_cooling_curves("ASHP Cooler").expect("cooling");
    // They should have the same number of variants but different coefficients
    assert_eq!(heat.variants.len(), cool.variants.len());
    assert!(
        (heat.variants[0].eir_t.coeffs[0] - cool.variants[0].eir_t.coeffs[0]).abs() > 0.01,
        "heating and cooling EIR coefficients should differ"
    );
}

fn resolve<'a>(
    store: &'a DefaultsStore,
    equipment: &str,
    kind: hares_input::HvacRatingKind,
    value: f64,
    speeds: usize,
) -> hares_input::ResolvedMultispeed<'a> {
    store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: equipment,
            kind,
            value,
            speeds,
        })
        .expect("multi-speed resolution")
}

#[test]
fn exact_anchor_hit_borrows_the_stored_row() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let resolved = resolve(
        &store,
        "MSHP Cooler",
        hares_input::HvacRatingKind::Seer,
        16.0,
        4,
    );
    assert_eq!(resolved.match_kind.rating, hares_input::RatingMatch::Exact);
    assert_eq!(resolved.match_kind.speed, hares_input::SpeedMatch::Declared);
    assert!(
        matches!(&resolved.row, std::borrow::Cow::Borrowed(_)),
        "an exact declared hit must borrow the stored row, not rebuild it"
    );
    assert_eq!(resolved.row.efficiency_value, 16.0);
    assert_eq!(resolved.row.cops, vec![4.33748, 3.66, 3.33, 2.99]);
}

#[test]
fn anchor_hit_within_tolerance_is_exact_from_either_side() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // 16.0 is a stored ASHP Cooler anchor. A request within the exactness
    // tolerance from either side must still borrow the anchor rather than
    // interpolate; the above-anchor side is the one a plain
    // `partition_point` naturally skips.
    for value in [16.0, 16.0 + 0.5e-12, 16.0 - 0.5e-12] {
        let resolved = resolve(
            &store,
            "ASHP Cooler",
            hares_input::HvacRatingKind::Seer,
            value,
            2,
        );
        assert_eq!(
            resolved.match_kind.rating,
            hares_input::RatingMatch::Exact,
            "value {value} must be an exact anchor hit"
        );
        assert!(
            matches!(&resolved.row, std::borrow::Cow::Borrowed(_)),
            "value {value} must borrow the stored row"
        );
        assert_eq!(resolved.row.efficiency_value, 16.0);
    }
    // Just outside the tolerance the lookup interpolates.
    let resolved = resolve(
        &store,
        "ASHP Cooler",
        hares_input::HvacRatingKind::Seer,
        16.0 + 2e-12,
        2,
    );
    assert!(
        matches!(
            resolved.match_kind.rating,
            hares_input::RatingMatch::Interpolated { .. }
        ),
        "a request outside the tolerance must interpolate, got {:?}",
        resolved.match_kind.rating
    );
}

#[test]
fn air_conditioner_multispeed_2_speed_seer_17() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "Air Conditioner",
        hares_input::HvacRatingKind::Seer,
        17.0,
        2,
    )
    .row;
    assert_eq!(p.number_of_speeds, 2);
    assert_eq!(p.capacity_ratios.len(), 2);
    assert!(
        (p.capacity_ratios[0] - 0.72).abs() < 1e-4,
        "first capacity ratio should be ~0.72"
    );
    assert!(
        (p.capacity_ratios[1] - 1.0).abs() < 1e-4,
        "last capacity ratio should be 1.0"
    );
    assert!(p.cops[0] > 3.0, "COP at stage 1 should be > 3");
    assert!(p.cops[1] > 3.0, "COP at stage 2 should be > 3");
}

#[test]
fn air_conditioner_multispeed_4_speed_seer_24() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "Air Conditioner",
        hares_input::HvacRatingKind::Seer,
        24.0,
        4,
    )
    .row;
    assert_eq!(p.number_of_speeds, 4);
    assert_eq!(p.capacity_ratios.len(), 4);
    assert!(
        (p.capacity_ratios.last().copied().unwrap() - 1.0).abs() < 1e-4,
        "last capacity ratio should be 1.0"
    );
    assert!(!p.shrs.is_empty(), "SHRs should be populated");
}

#[test]
fn in_range_lookup_interpolates_cops_and_shrs() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // 16.5 SEER lies between the 16.0 and 17.0 two-speed anchors.
    let resolved = resolve(
        &store,
        "ASHP Cooler",
        hares_input::HvacRatingKind::Seer,
        16.5,
        2,
    );
    assert!(
        matches!(
            resolved.match_kind.rating,
            hares_input::RatingMatch::Interpolated { .. }
        ),
        "an in-range lookup must interpolate, got {:?}",
        resolved.match_kind.rating
    );
    let expected_cops = [(4.33748 + 4.64342) / 2.0, (3.99889 + 4.29226) / 2.0];
    for (i, (actual, expected)) in resolved.row.cops.iter().zip(expected_cops).enumerate() {
        assert!(
            (actual - expected).abs() < 1e-9,
            "interpolated COP{} = {actual}, expected {expected}",
            i + 1
        );
    }
    // SHRs are equal across the two brackets, so they pass through unchanged.
    assert_eq!(resolved.row.shrs, vec![0.71597, 0.72878]);
    // The capacity ratios are taken from the lower bracket.
    assert_eq!(resolved.row.capacity_ratios, vec![0.72, 1.0]);
}

#[test]
fn unsorted_shipped_family_resolves_monotonically() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // The shipped 2-speed ASHP Heater rows are not in efficiency order
    // (8.7, 8.94, 9.0, 9.2, 9.3, 9.76, 9.06, 9.65, 9.88), so the load-time
    // sort is what makes an in-between lookup bracket the right anchors.
    let resolved = resolve(
        &store,
        "ASHP Heater",
        hares_input::HvacRatingKind::Hspf,
        9.1,
        2,
    );
    match resolved.match_kind.rating {
        hares_input::RatingMatch::Interpolated { lower, upper, .. } => {
            assert_eq!(lower.value, 9.06);
            assert_eq!(upper.value, 9.2);
        }
        other => panic!("expected interpolation between 9.06 and 9.2, got {other:?}"),
    }
}

#[test]
fn interpolation_reports_airflow_mismatch_when_brackets_disagree() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // The MSHP Cooler 14.5 and 16.0 rows carry different stage-3 airflow
    // ratios (0.76471 vs 0.76), so an in-between lookup must flag it.
    let resolved = resolve(
        &store,
        "MSHP Cooler",
        hares_input::HvacRatingKind::Seer,
        15.0,
        4,
    );
    assert!(
        resolved.match_kind.airflow_mismatch,
        "differing bracket airflow ratios must set airflow_mismatch"
    );
    // The SHRs differ between the two brackets at stages 3 and 4, so they
    // must interpolate too (t = 1/3 between 14.5 and 16.0 SEER).
    let expected_shr_2 = (2.0 / 3.0) * 0.75709 + (1.0 / 3.0) * 0.76;
    let expected_shr_3 = (2.0 / 3.0) * 0.70255 + (1.0 / 3.0) * 0.7;
    assert!(
        (resolved.row.shrs[2] - expected_shr_2).abs() < 1e-12,
        "stage 3 SHR {} must interpolate to {expected_shr_2}",
        resolved.row.shrs[2]
    );
    assert!(
        (resolved.row.shrs[3] - expected_shr_3).abs() < 1e-12,
        "stage 4 SHR {} must interpolate to {expected_shr_3}",
        resolved.row.shrs[3]
    );
}

#[test]
fn in_range_interpolation_rejects_incompatible_bracket_shapes() {
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 1,SHR 2\n\
MSHP Cooler,13.0 SEER,2,0.70,0.80,3.5,1.0,1.0,2.8,0.80,0.75\n\
MSHP Cooler,16.0 SEER,2,0.75,0.80,4.3,1.0,1.0,3.0,0.80,0.75\n",
    );
    let store = DefaultsStore::load(dir.path()).expect("load defaults");
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "MSHP Cooler",
            kind: hares_input::HvacRatingKind::Seer,
            value: 14.5,
            speeds: 2,
        })
        .expect_err("brackets with different capacity ratios must be refused");
    assert_eq!(
        error,
        hares_input::MultispeedResolveError::IncompatibleBracketShape
    );

    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 1,SHR 2\n\
MSHP Cooler,13.0 SEER,2,0.70,0.80,3.5,1.0,1.0,2.8,0.80,0.75\n\
MSHP Cooler,16.0 SEER,2,0.70,0.80,4.3,1.0,1.0,3.0,,\n",
    );
    let store = DefaultsStore::load(dir.path()).expect("load defaults");
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "MSHP Cooler",
            kind: hares_input::HvacRatingKind::Seer,
            value: 14.5,
            speeds: 2,
        })
        .expect_err("brackets with different SHR counts must be refused");
    assert_eq!(
        error,
        hares_input::MultispeedResolveError::IncompatibleBracketShape
    );
}

#[test]
fn out_of_range_lookup_extrapolates_and_holds_ratios() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // The ASHP Cooler 4-speed family tops out at 24.0 SEER; 25.0 extrapolates.
    let resolved = resolve(
        &store,
        "ASHP Cooler",
        hares_input::HvacRatingKind::Seer,
        25.0,
        4,
    );
    let anchor_value = match resolved.match_kind.rating {
        hares_input::RatingMatch::Extrapolated { anchor, clamped } => {
            assert!(!clamped, "a mild extrapolation must not clamp");
            anchor.value
        }
        other => panic!("expected an extrapolated match, got {other:?}"),
    };
    assert_eq!(anchor_value, 24.0);
    assert_eq!(
        resolved.row.capacity_ratios,
        vec![0.36, 0.51, 0.67, 1.0],
        "capacity ratios are held at the boundary anchor"
    );
    let factor = 25.0 / 24.0;
    assert!(
        (resolved.row.cops[3] - 6.135874106 * factor).abs() < 1e-9,
        "COPs scale proportionally from the anchor"
    );
}

#[test]
fn extrapolation_clamps_to_the_metric_physical_bounds() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // A very high SEER drives the scaled COP past the vapor-compression
    // ceiling of 20.0.
    let resolved = resolve(
        &store,
        "ASHP Cooler",
        hares_input::HvacRatingKind::Seer,
        100.0,
        4,
    );
    assert!(
        matches!(
            resolved.match_kind.rating,
            hares_input::RatingMatch::Extrapolated { clamped: true, .. }
        ),
        "an out-of-bounds extrapolation must record the clamp"
    );
    assert!(
        resolved.row.cops.iter().all(|cop| *cop <= 20.0),
        "COPs must be clamped to the vapor-compression ceiling, got {:?}",
        resolved.row.cops
    );

    // A very low AFUE drives the combustion efficiency below the 0.5 floor.
    let furnace = resolve(
        &store,
        "Gas Furnace",
        hares_input::HvacRatingKind::Afue,
        10.0,
        2,
    );
    assert!(
        matches!(
            furnace.match_kind.rating,
            hares_input::RatingMatch::Extrapolated { clamped: true, .. }
        ),
        "a low-AFUE extrapolation must record the clamp"
    );
    assert_eq!(
        furnace.row.cops,
        vec![0.5, 0.5],
        "combustion efficiency clamps to the [0.5, 1.0] range"
    );

    let low_dx = resolve(
        &store,
        "ASHP Cooler",
        hares_input::HvacRatingKind::Seer,
        1.0,
        4,
    );
    assert!(matches!(
        low_dx.match_kind.rating,
        hares_input::RatingMatch::Extrapolated { clamped: true, .. }
    ));
    assert_eq!(low_dx.row.cops, vec![0.5; 4]);

    let high_furnace = resolve(
        &store,
        "Gas Furnace",
        hares_input::HvacRatingKind::Afue,
        120.0,
        2,
    );
    assert!(matches!(
        high_furnace.match_kind.rating,
        hares_input::RatingMatch::Extrapolated { clamped: true, .. }
    ));
    assert_eq!(high_furnace.row.cops, vec![1.0, 1.0]);
}

#[test]
fn gas_furnace_afue_interpolates_in_range() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // Shipped 2-speed Gas Furnace anchors sit at 80 AFUE ([0.78, 0.80]) and
    // 90 AFUE ([0.88, 0.90]), so 85 AFUE interpolates to the exact midpoint.
    let resolved = resolve(
        &store,
        "Gas Furnace",
        hares_input::HvacRatingKind::Afue,
        85.0,
        2,
    );
    match resolved.match_kind.rating {
        hares_input::RatingMatch::Interpolated {
            lower,
            upper,
            fraction,
        } => {
            assert_eq!(lower.value, 80.0);
            assert_eq!(upper.value, 90.0);
            assert!((fraction - 0.5).abs() < 1e-12);
        }
        other => panic!("expected an interpolated AFUE match, got {other:?}"),
    }
    assert_eq!(resolved.row.capacity_ratios, vec![0.65, 1.0]);
    assert!((resolved.row.cops[0] - 0.83).abs() < 1e-12);
    assert!((resolved.row.cops[1] - 0.85).abs() < 1e-12);
}

#[test]
fn kw_per_ton_extrapolation_scales_cop_inversely() {
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 2\n\
Custom Chiller,1.0 kW/ton,2,0.5,0.5,4.0,0.8,1.0,1.0,3.5,0.75\n",
    );
    let store = DefaultsStore::load(dir.path()).expect("load custom kW/ton defaults");

    // Better efficiency (lower kW/ton = 0.5) must double COP.
    let better = resolve(
        &store,
        "Custom Chiller",
        hares_input::HvacRatingKind::KwPerTon,
        0.5,
        2,
    );
    assert!(matches!(
        better.match_kind.rating,
        hares_input::RatingMatch::Extrapolated { clamped: false, .. }
    ));
    assert!((better.row.cops[0] - 8.0).abs() < 1e-12);
    assert!((better.row.cops[1] - 7.0).abs() < 1e-12);

    // Worse efficiency (higher kW/ton = 2.0) must halve COP.
    let worse = resolve(
        &store,
        "Custom Chiller",
        hares_input::HvacRatingKind::KwPerTon,
        2.0,
        2,
    );
    assert!(matches!(
        worse.match_kind.rating,
        hares_input::RatingMatch::Extrapolated { clamped: false, .. }
    ));
    assert!((worse.row.cops[0] - 2.0).abs() < 1e-12);
    assert!((worse.row.cops[1] - 1.75).abs() < 1e-12);
}

#[test]
fn downsampling_four_to_two_preserves_the_top_capacity_ratio() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let resolved = resolve(
        &store,
        "MSHP Cooler",
        hares_input::HvacRatingKind::Seer,
        20.0,
        2,
    );
    match &resolved.match_kind.speed {
        hares_input::SpeedMatch::Downsampled {
            source_speeds,
            indices,
            source_top_capacity_ratio,
        } => {
            assert_eq!(*source_speeds, 4);
            assert_eq!(indices, &vec![0, 3]);
            assert!(
                (source_top_capacity_ratio - 1.2).abs() < 1e-12,
                "the source top-capacity ratio must be preserved, got {source_top_capacity_ratio}"
            );
        }
        other => panic!("expected a downsampled match, got {other:?}"),
    }
    assert_eq!(resolved.row.number_of_speeds, 2);
    assert_eq!(
        resolved.row.capacity_ratios,
        vec![0.48889, 1.2],
        "downsampling keeps the endpoint stages"
    );
}

#[test]
fn upsampling_to_more_speeds_than_the_family_carries_is_refused() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // Gas Furnace only ships a 2-speed family; a 4-speed request cannot be
    // satisfied by duplicating stages.
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "Gas Furnace",
            kind: hares_input::HvacRatingKind::Afue,
            value: 80.0,
            speeds: 4,
        })
        .expect_err("upsampling must be refused");
    assert!(matches!(
        error,
        hares_input::MultispeedResolveError::NoFamily { .. }
    ));
}

#[test]
fn cross_kind_query_is_refused_and_reports_available_kinds() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // The shipped CSV carries no CSPF rows; the store must never substitute
    // its SEER family for a CSPF request.
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "MSHP Cooler",
            kind: hares_input::HvacRatingKind::Cspf,
            value: 5.0,
            speeds: 4,
        })
        .expect_err("a cross-kind request must be refused");
    match error {
        hares_input::MultispeedResolveError::NoFamily {
            available_kinds,
            available_speeds,
        } => {
            assert_eq!(available_kinds, vec![hares_input::HvacRatingKind::Seer]);
            assert_eq!(available_speeds, vec![4]);
        }
        other => panic!("expected NoFamily, got {other:?}"),
    }
}

#[test]
fn native_cspf_rows_load_and_resolve_without_crossing_kinds() {
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 1,SHR 2\n\
MSHP Cooler,5.0 CSPF,2,0.7,0.8,4.0,1.0,1.0,3.0,0.8,0.75\n",
    );
    let store = DefaultsStore::load(dir.path()).expect("load defaults");
    // A custom defaults tree that supplies native CSPF rows resolves them.
    let resolved = resolve(
        &store,
        "MSHP Cooler",
        hares_input::HvacRatingKind::Cspf,
        5.0,
        2,
    );
    assert_eq!(resolved.match_kind.rating, hares_input::RatingMatch::Exact);
    // A SEER query must not fall back to the CSPF family.
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "MSHP Cooler",
            kind: hares_input::HvacRatingKind::Seer,
            value: 16.0,
            speeds: 2,
        })
        .expect_err("SEER must not cross into the CSPF family");
    assert!(matches!(
        error,
        hares_input::MultispeedResolveError::NoFamily { .. }
    ));
}

#[test]
fn invalid_ratings_are_rejected() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let error = store
            .resolve_hvac_multispeed(hares_input::MultispeedQuery {
                equipment_name: "ASHP Cooler",
                kind: hares_input::HvacRatingKind::Seer,
                value,
                speeds: 2,
            })
            .expect_err("a non-positive or non-finite rating must be refused");
        assert_eq!(error, hares_input::MultispeedResolveError::InvalidRating);
    }
}

#[test]
fn zero_speeds_is_rejected() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let error = store
        .resolve_hvac_multispeed(hares_input::MultispeedQuery {
            equipment_name: "ASHP Cooler",
            kind: hares_input::HvacRatingKind::Seer,
            value: 16.0,
            speeds: 0,
        })
        .expect_err("a zero-speed request must be refused");
    assert_eq!(
        error,
        hares_input::MultispeedResolveError::UnsupportedSpeedCount
    );
}

#[test]
fn gshp_cooler_multispeed_2_speed_eer_20() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "GSHP Cooler",
        hares_input::HvacRatingKind::Eer,
        20.0,
        2,
    )
    .row;
    assert_eq!(p.number_of_speeds, 2);
    assert!(
        p.cops[0] > 5.0,
        "GSHP COP should be higher than ASHP due to ground source"
    );
}

#[test]
fn gshp_cooler_eer_kind_direct_lookup() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    // GSHP Cooler entries use "EER" as efficiency kind; verify a direct
    // lookup by EER kind succeeds against the CSV entries.
    let _ = resolve(
        &store,
        "GSHP Cooler",
        hares_input::HvacRatingKind::Eer,
        18.0,
        2,
    );
}

#[test]
fn gshp_heater_multispeed_2_speed_hspf_10() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "GSHP Heater",
        hares_input::HvacRatingKind::Hspf,
        10.0,
        2,
    )
    .row;
    assert_eq!(p.number_of_speeds, 2);
    assert!(p.cops[0] > 4.0, "GSHP heating COP should be > 4");
}

#[test]
fn gshp_heater_multispeed_4_speed_hspf_14() {
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "GSHP Heater",
        hares_input::HvacRatingKind::Hspf,
        14.0,
        4,
    )
    .row;
    assert_eq!(p.number_of_speeds, 4);
    assert_eq!(p.capacity_ratios.len(), 4);
}

#[test]
fn mshp_cooler_14_5_seer_row_is_ochres() {
    // OCHRE's 14.5 SEER MSHP Cooler row is its own per-product entry
    // ("testing_500 - bldg0000120", the same calibrated building as the
    // 13.0 SEER row); a previous state of the shipped CSV re-derived it by
    // interpolation, which is a broken window: the reference's data is the
    // reference's data (D-020). The verbatim pin covers the whole row; this
    // store-level check names the row so a re-derivation fails loudly here.
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let p = resolve(
        &store,
        "MSHP Cooler",
        hares_input::HvacRatingKind::Seer,
        14.5,
        4,
    )
    .row;
    let expected_cops = [4.36175, 3.77512, 3.17313, 2.34548];
    for (i, (a, e)) in p.cops.iter().zip(expected_cops).enumerate() {
        assert!(
            (a - e).abs() < 1e-6,
            "MSHP Cooler 14.5 SEER COP {} = {a}, expected OCHRE's {e}",
            i + 1
        );
    }
}

#[test]
fn mshp_heater_rows_match_ochre_capacity_ratios_and_cops() {
    // All seven shipped `MSHP Heater` rows are OCHRE's
    // `ochre/defaults/HVAC Multispeed Parameters.csv` rows: capacity
    // ratios 0.4/0.6/0.8/1.2 of rated (the top stage exceeds rated) with the
    // per-stage COPs declining with speed. OCHRE applies the row to every
    // mini-split whose input declares no stage list and raises when the rated
    // efficiency has no row (HVAC.py:774-786), so the row is the reference's
    // no-input default stage table. A previous state of this file renormalized
    // the ratios to a 1.0 top (0.33333/0.5/0.66667/1.0) and re-derived the
    // 11.0 HSPF row's COPs; both were broken windows (D-020).
    let store = DefaultsStore::load(&defaults_dir()).expect("load defaults");
    let expected_cops: Vec<(&str, [f64; 4])> = vec![
        ("8.2", [4.19929, 3.36672, 3.08195, 2.79114]),
        ("9.2", [5.14266, 3.96, 3.53, 3.11]),
        ("9.5", [5.14266, 4.12161, 3.77355, 3.41917]),
        ("11.0", [4.55, 4.36, 4.17, 3.98]),
        ("13.0", [7.893351479, 6.282661747, 5.758473142, 5.2460162]),
        ("13.3", [7.74616, 6.20218, 5.68075, 5.15429]),
        ("14.0", [8.399982335, 6.724045293, 6.159368877, 5.590475552]),
    ];
    for (hspf, cops) in expected_cops {
        let row = resolve(
            &store,
            "MSHP Heater",
            hares_input::HvacRatingKind::Hspf,
            hspf.parse::<f64>().unwrap(),
            4,
        )
        .row;
        assert!(
            row.capacity_ratios
                .iter()
                .zip([0.4, 0.6, 0.8, 1.2])
                .all(|(a, e)| (a - e).abs() < 1e-5),
            "MSHP Heater {hspf} HSPF capacity ratios {:?} must be OCHRE's [0.4, 0.6, 0.8, 1.2]",
            row.capacity_ratios
        );
        for (i, (a, e)) in row.cops.iter().zip(cops).enumerate() {
            assert!(
                (a - e).abs() < 1e-6,
                "MSHP Heater {hspf} HSPF COP {} = {a}, expected {e}",
                i + 1
            );
        }
    }
}

/// The required CSVs a loadable tree carries beside the files under test:
/// the water-heating CSV and the envelope LUT's three CSVs, header-only.
fn write_required_csvs(dir: &std::path::Path) {
    let wh = dir.join("water_heating");
    std::fs::create_dir_all(&wh).unwrap();
    std::fs::write(
        wh.join("default_paramters.csv"),
        "Description,Name,Value,Units\n",
    )
    .unwrap();
    let env = dir.join("envelope");
    std::fs::create_dir_all(&env).unwrap();
    std::fs::write(
        env.join("Envelope Boundary Types.csv"),
        "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n",
    )
    .unwrap();
    std::fs::write(
        env.join("Envelope Materials.csv"),
        "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n",
    )
    .unwrap();
    std::fs::write(
        env.join("Envelope Boundaries.csv"),
        "Boundary Name,Exterior Zone Label,Interior Zone Label\n",
    )
    .unwrap();
}

/// Write the minimum defaults tree a load needs, with the given multispeed
/// CSV content.
fn write_minimal_defaults_tree(dir: &std::path::Path, multispeed_csv: &str) {
    std::fs::write(
        dir.join("zip_parameters.toml"),
        "[test_equipment]\nzp=0.0\nip=0.0\npp=1.0\nzq=0.0\niq=0.0\npq=0.0\npf=1.0\n",
    )
    .unwrap();
    std::fs::write(dir.join("HVAC Multispeed Parameters.csv"), multispeed_csv).unwrap();
    std::fs::create_dir_all(dir.join("generator")).unwrap();
    std::fs::write(
        dir.join("generator").join("efficiency_curve.toml"),
        "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.0\n\
         [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 1.0\n",
    )
    .unwrap();
    let ev_dir = dir.join("ev");
    std::fs::create_dir_all(&ev_dir).unwrap();
    let mut mapping = String::from(
        "profile_column,vehicle_type,profile_file,capacity_kwh,charger_power_kw,efficiency\n",
    );
    for i in 1..=35 {
        mapping.push_str(&format!(
            "Vehicle {i},MY2030_BEV_SUV,pdf_Veh{},117.6,10.26,0.9\n",
            ((i - 1) % 4) + 1
        ));
    }
    for i in 36..=50 {
        mapping.push_str(&format!(
            "Vehicle {i},MY2030_PHEV_SUV,pdf_Veh{},14.8,7.2,0.9\n",
            ((i - 1) % 4) + 1
        ));
    }
    std::fs::write(ev_dir.join("vehicle_mapping.csv"), mapping).unwrap();
    write_required_csvs(dir);
}

#[test]
fn invalid_multispeed_rows_are_rejected_at_load() {
    // A duplicate efficiency anchor makes the family's efficiency axis
    // ambiguous, so the load must fail naming the row rather than resolving
    // to whichever anchor the sort placed first.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2\n\
MSHP Cooler,16.0 SEER,2,0.70,0.80,3.5,1.0,1.0,3.0\n\
MSHP Cooler,16.0 SEER,2,0.70,0.80,4.3,1.0,1.0,3.2\n",
    );
    let error = DefaultsStore::load(dir.path()).expect_err("duplicate anchors must fail the load");
    assert!(
        error.to_string().contains("duplicate efficiency anchors"),
        "the load error must name the duplicate anchor, got: {error}"
    );

    // A non-positive COP is not a physical stage table.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2\n\
MSHP Cooler,16.0 SEER,2,0.70,0.80,0.0,1.0,1.0,3.0\n",
    );
    let error = DefaultsStore::load(dir.path()).expect_err("a zero COP must fail the load");
    assert!(
        error.to_string().contains("COP"),
        "the load error must name the invalid COP, got: {error}"
    );

    // A present but malformed speed count must not become a one-speed row.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\n\
MSHP Cooler,16.0 SEER,two,0.70,0.80,3.5\n",
    );
    let error =
        DefaultsStore::load(dir.path()).expect_err("a malformed speed count must fail the load");
    assert!(
        error.to_string().contains("Number of Speeds"),
        "the load error must name the malformed speed count, got: {error}"
    );

    // A named row with rating metadata but no COP must reach validation rather
    // than disappearing from the family index.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\n\
MSHP Cooler,16.0 SEER,1,0.70,0.80,\n",
    );
    let error =
        DefaultsStore::load(dir.path()).expect_err("a row without its COP must fail the load");
    assert!(
        error.to_string().contains("COP"),
        "the load error must name the missing COP stage, got: {error}"
    );

    // SHR is optional, but present malformed text is not an absent value.
    // Treating it as absent would silently replace the declared coil split
    // with the equipment's derived default.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 2\n\
MSHP Cooler,16.0 SEER,2,0.70,0.80,3.5,not-a-number,1.0,1.0,3.0,not-a-number\n",
    );
    let error =
        DefaultsStore::load(dir.path()).expect_err("malformed SHR values must fail the load");
    assert!(
        error.to_string().contains("SHR"),
        "the load error must name the malformed SHR field, got: {error}"
    );

    // A non-positive efficiency rating is not a valid anchor.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\n\
MSHP Cooler,0.0 SEER,1,1.0,1.0,3.5\n",
    );
    let error = DefaultsStore::load(dir.path())
        .expect_err("a non-positive efficiency value must fail the load");
    assert!(
        error.to_string().contains("efficiency value"),
        "the load error must name the invalid efficiency value, got: {error}"
    );

    // A non-positive capacity ratio is not a valid stage table.
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\n\
MSHP Cooler,16.0 SEER,1,0.0,1.0,3.5\n",
    );
    let error = DefaultsStore::load(dir.path())
        .expect_err("a non-positive capacity ratio must fail the load");
    assert!(
        error.to_string().contains("capacity ratio"),
        "the load error must name the invalid capacity ratio, got: {error}"
    );

    // Numeric SHR values must lie within (0, 1].
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1\n\
MSHP Cooler,16.0 SEER,1,1.0,1.0,3.5,1.2\n",
    );
    let error =
        DefaultsStore::load(dir.path()).expect_err("an out-of-range SHR must fail the load");
    assert!(
        error.to_string().contains("SHR") && error.to_string().contains("(0, 1]"),
        "the load error must name the invalid SHR range, got: {error}"
    );
}

#[test]
fn multispeed_stage_vectors_must_match_the_declared_speed_count() {
    let dir = tempfile::tempdir().unwrap();
    write_minimal_defaults_tree(
        dir.path(),
        "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1,Capacity Ratio 4,Air Flow Ratio 4,COP 4,SHR 4\n\
MSHP Cooler,20.0 SEER,4,0.4,0.4,4.0,0.8,1.2,1.2,2.8,0.65\n",
    );

    let error = DefaultsStore::load(dir.path())
        .expect_err("a row missing stages 2 and 3 must not enter the family index");
    assert!(
        error.to_string().contains("declares 4 speeds"),
        "the load error must name the declared stage count, got: {error}"
    );
}

#[test]
fn shipped_multispeed_rows_match_ochre_verbatim() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let ochre_csv = root.join("vendors/OCHRE/ochre/defaults/HVAC Multispeed Parameters.csv");
    let shipped_csv = defaults_dir().join("HVAC Multispeed Parameters.csv");
    let ochre_bytes = std::fs::read(&ochre_csv).expect("vendored OCHRE multispeed CSV is readable");
    let shipped_bytes = std::fs::read(&shipped_csv).expect("shipped multispeed CSV is readable");

    let ochre_block: Vec<&[u8]> = ochre_bytes.split_inclusive(|&b| b == b'\n').collect();
    let shipped_lines: Vec<&[u8]> = shipped_bytes.split_inclusive(|&b| b == b'\n').collect();
    assert!(
        shipped_lines.len() >= ochre_block.len(),
        "shipped multispeed CSV must carry the vendored block ({} lines) before its \
         HARES-only families, found {} lines",
        ochre_block.len(),
        shipped_lines.len(),
    );

    let diverging: Vec<String> = ochre_block
        .iter()
        .zip(shipped_lines.iter())
        .enumerate()
        .filter(|(_, (ochre, shipped))| ochre != shipped)
        .map(|(i, (ochre, shipped))| {
            format!(
                "line {}: shipped {:?} != vendored {:?}",
                i + 1,
                String::from_utf8_lossy(shipped),
                String::from_utf8_lossy(ochre),
            )
        })
        .collect();
    assert!(
        diverging.is_empty(),
        "shipped multispeed CSV's first {} lines must be OCHRE's block byte for byte; \
         diverging lines:\n{}",
        ochre_block.len(),
        diverging.join("\n"),
    );
}
