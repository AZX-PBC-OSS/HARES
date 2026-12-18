use std::path::Path;

use hares_input::envelope_lut::{
    BoundarySurfaceClass, EnvelopeLookup, EnvelopeLookupError, EnvelopeLookupFilters,
    EnvelopeLutError, FilterOutcome, LutFilterColumn, LutFilterPolicy, RowSelection,
    resolve_boundary_name,
};
use hares_input::hpxml::building::{BoundaryType, FloorOrCeiling, ZoneType};

fn defaults_envelope_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python/hares/defaults")
        .join("envelope")
}

const BOUNDARY_TYPES_HEADER: &str = "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n";
const MATERIALS_HEADER: &str =
    "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n";
const BOUNDARIES: &str = "Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label\n\
                          Exterior Wall,EW,EXT,LIV\n";

/// A scratch `defaults/envelope` directory from three CSV bodies.
fn scratch_lut_dir(boundary_types: &str, materials: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create scratch defaults dir");
    std::fs::write(
        dir.path().join("Envelope Boundary Types.csv"),
        format!("{BOUNDARY_TYPES_HEADER}{boundary_types}"),
    )
    .expect("write boundary types CSV");
    std::fs::write(
        dir.path().join("Envelope Materials.csv"),
        format!("{MATERIALS_HEADER}{materials}"),
    )
    .expect("write materials CSV");
    std::fs::write(dir.path().join("Envelope Boundaries.csv"), BOUNDARIES)
        .expect("write boundaries CSV");
    dir
}

// ── Loading ─────────────────────────────────────────────────────────────────

#[test]
fn loads_real_envelope_csvs() {
    let dir = defaults_envelope_dir();
    let lut = EnvelopeLookup::load(&dir).expect("load envelope CSVs");
    // Spot-check: "Exterior Wall" should have at least one boundary type entry.
    let result = lut
        .lookup("Exterior Wall", None, None, None, Some(10.0))
        .expect("Exterior Wall should match something");
    assert!(!result.layers.is_empty(), "should have material layers");
    assert!(result.provenance.row.assembly_r_value_m2_k_w > 0.0);
}

#[test]
fn missing_directory_returns_error() {
    let err = EnvelopeLookup::load(Path::new("/nonexistent/path")).unwrap_err();
    assert!(matches!(err, EnvelopeLutError::MissingFile(_)));
}

// ── Lookup matching ─────────────────────────────────────────────────────────

#[test]
fn exterior_wall_woodstud_matches_by_construction_type() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, None, Some(15.0))
        .expect("should match WoodStud exterior wall");
    assert!(
        result.provenance.row.boundary_type.contains("WoodStud"),
        "matched type should contain WoodStud, got: {}",
        result.provenance.row.boundary_type
    );
    assert!(!result.layers.is_empty());
}

#[test]
fn attic_roof_matches_with_finish_type() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    let result = lut
        .lookup(
            "Attic Roof",
            Some("Pitched"),
            Some("asphalt or fiberglass shingles"),
            None,
            None,
        )
        .expect("should match Attic Roof");
    assert!(!result.layers.is_empty());
}

#[test]
fn attic_floor_r_value_picks_closest() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();

    // R-38 exactly
    let r38 = lut
        .lookup("Attic Floor", None, None, Some("R-38"), None)
        .expect("R-38 attic floor");
    assert!(!r38.layers.is_empty());

    // R-39 should still pick R-38 (closest)
    let r39 = lut
        .lookup("Attic Floor", None, None, None, Some(39.0))
        .expect("R-39 closest match");
    assert!(!r39.layers.is_empty());
}

#[test]
fn unknown_boundary_name_fails_closed() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let err = lut
            .lookup_with_policy("Nonexistent Boundary", None, None, None, None, policy)
            .expect_err("an unknown boundary name must fail closed");
        assert_eq!(
            err,
            EnvelopeLookupError::UnknownBoundaryName {
                boundary_name: "Nonexistent Boundary".to_string(),
            }
        );
    }
}

#[test]
fn window_boundary_type_rows_have_no_materials_and_fail_closed() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    // Windows use the U-factor path; the LUT carries their vintage rows but
    // no material stack, so every lookup fails closed rather than returning
    // an empty layer set.
    let err = lut
        .lookup("Window", None, None, None, None)
        .expect_err("a Window lookup must fail closed");
    assert!(matches!(err, EnvelopeLookupError::AmbiguousRows { .. }));
    let err = lut
        .lookup_with_policy(
            "Window",
            None,
            None,
            None,
            None,
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a Window lookup must fail closed in both policies");
    assert!(matches!(err, EnvelopeLookupError::MissingMaterials { .. }));
}

#[test]
fn foundation_wall_has_layers() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    let result = lut
        .lookup("Foundation Wall", None, None, None, Some(5.0))
        .expect("Foundation Wall");
    assert!(!result.layers.is_empty());
    // All layers should have non-negative values
    for layer in &result.layers {
        assert!(layer.resistance_m2_k_w >= 0.0);
        assert!(layer.capacitance_kj_m2_k >= 0.0);
    }
}

#[test]
fn rim_joist_lookup_succeeds() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    let result = lut
        .lookup("Rim Joist", None, None, None, Some(10.0))
        .expect("Rim Joist should be in the LUT");
    assert!(!result.layers.is_empty());
}

#[test]
fn foundation_floor_lookup_succeeds() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    let result = lut
        .lookup("Foundation Floor", None, None, None, Some(2.0))
        .expect("Foundation Floor should be in the LUT");
    assert!(!result.layers.is_empty());
}

#[test]
fn high_r_value_treated_as_minimal() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    // OCHRE: R >= 100 → minimal at R500
    let r = lut
        .lookup("Attic Floor", None, None, None, Some(150.0))
        .expect("high R should match Minimal");
    // Minimal attic floor has very high matched R-value (>80 m²·K/W)
    assert!(
        r.provenance.row.assembly_r_value_m2_k_w > 80.0,
        "should match Minimal variant, got R={}",
        r.provenance.row.assembly_r_value_m2_k_w
    );
}

/// The explicit combined standard film sum drives nearest-row selection,
/// while the compatibility wrappers (`lookup`, `lookup_with_policy`, and
/// `convention_films`) keep the legacy two-constant OCHRE convention.
#[test]
fn standard_film_sum_drives_nearest_row_selection_and_wrappers_keep_the_legacy_convention() {
    let dir = scratch_lut_dir(
        "Interior Wall,TypeA,,,,1.0\nInterior Wall,TypeB,,,,1.6\n",
        "Interior Wall,TypeA,1.0,10.0\nInterior Wall,TypeB,1.6,20.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).expect("load scratch LUT");

    // With the legacy 0.1585 film, 1.6 is nearer to the 1.5 target.
    // With the inter-zone wall's 0.23951 standard film, 1.0 is nearer.
    let legacy = lut
        .lookup("Interior Wall", None, None, None, Some(1.5))
        .expect("legacy lookup matches a row");
    assert_eq!(legacy.provenance.row.boundary_type, "TypeB");

    let explicit = lut
        .lookup_with_standard_films(
            "Interior Wall",
            EnvelopeLookupFilters::default(),
            Some(1.5),
            0.23951,
            LutFilterPolicy::FailClosed,
        )
        .expect("the explicit film sum selects a row");
    assert_eq!(explicit.provenance.row.boundary_type, "TypeA");
    assert!(matches!(
        explicit.provenance.selection,
        RowSelection::NearestR { .. }
    ));

    let with_policy = lut
        .lookup_with_policy(
            "Interior Wall",
            None,
            None,
            None,
            Some(1.5),
            LutFilterPolicy::FailClosed,
        )
        .expect("the compatibility policy wrapper matches the legacy row");
    assert_eq!(with_policy.provenance.row.boundary_type, "TypeB");
    assert_eq!(lut.convention_films("Exterior Wall"), 0.1585);
    assert_eq!(lut.convention_films("Attic Floor"), 0.2642);
}

/// The explicit film sum also selects the construction nearest the high-R
/// minimal fallback target rather than only changing ordinary nearest-R rows.
#[test]
fn standard_film_sum_drives_high_r_minimal_fallback() {
    let dir = scratch_lut_dir(
        "Interior Wall,TypeA,,,,87.76049\nInterior Wall,TypeB,,,,87.8415\n",
        "Interior Wall,TypeA,1.0,10.0\nInterior Wall,TypeB,1.0,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).expect("load scratch LUT");

    // TypeB plus the legacy film and TypeA plus the inter-zone wall film
    // each equal the 88.0 minimal-fallback target exactly.
    let legacy = lut
        .lookup("Interior Wall", None, None, None, Some(20.0))
        .expect("legacy high-R lookup matches a row");
    assert_eq!(legacy.provenance.row.boundary_type, "TypeB");

    let explicit = lut
        .lookup_with_standard_films(
            "Interior Wall",
            EnvelopeLookupFilters::default(),
            Some(20.0),
            0.23951,
            LutFilterPolicy::FailClosed,
        )
        .expect("explicit-film high-R lookup matches a row");
    assert_eq!(explicit.provenance.row.boundary_type, "TypeA");
    assert!(matches!(
        explicit.provenance.selection,
        RowSelection::HighRMinimalFallback { .. }
    ));
}

// ── Boundary name resolution ────────────────────────────────────────────────

#[test]
fn wall_conditioned_outdoor_resolves_to_exterior_wall() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Exterior Wall")
    );
}

#[test]
fn wall_attic_outdoor_resolves_to_attic_wall() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Attic),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Attic Wall")
    );
}

#[test]
fn roof_attic_outdoor_resolves_to_attic_roof() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Roof,
            Some(&ZoneType::Attic),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Attic Roof")
    );
}

#[test]
fn roof_missing_exterior_defaults_to_outdoor() {
    // HPXML often omits ExteriorAdjacentTo for roofs
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Roof,
            Some(&ZoneType::Attic),
            None, // missing
            None,
        ),
        Some("Attic Roof")
    );
}

#[test]
fn floor_conditioned_attic_resolves_to_attic_floor() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Floor,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Attic),
            None,
        ),
        Some("Attic Floor")
    );
}

#[test]
fn floor_conditioned_foundation_resolves_to_foundation_ceiling() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Floor,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Foundation),
            None,
        ),
        Some("Foundation Ceiling")
    );
}

#[test]
fn slab_foundation_resolves_to_foundation_floor() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Slab,
            Some(&ZoneType::Foundation),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Foundation Floor")
    );
}

#[test]
fn slab_missing_exterior_defaults_correctly() {
    assert_eq!(
        resolve_boundary_name(&BoundaryType::Slab, Some(&ZoneType::Foundation), None, None),
        Some("Foundation Floor")
    );
}

#[test]
fn rim_joist_resolves() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::RimJoist,
            Some(&ZoneType::Foundation),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Rim Joist")
    );
}

#[test]
fn foundation_wall_resolves() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::FoundationWall,
            Some(&ZoneType::Foundation),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Foundation Wall")
    );
}

#[test]
fn window_returns_none() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Window,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        None
    );
}

#[test]
fn garage_wall_resolves() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Garage),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Garage Wall")
    );
}

#[test]
fn garage_attached_wall_resolves() {
    assert_eq!(
        resolve_boundary_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Garage),
            None,
        ),
        Some("Garage Attached Wall")
    );
}

#[test]
fn both_zones_missing_uses_defaults() {
    // Wall with no zones → defaults to Conditioned interior, Outdoor exterior
    assert_eq!(
        resolve_boundary_name(&BoundaryType::Wall, None, None, None),
        Some("Exterior Wall")
    );
}

#[test]
fn high_r_clamps_to_minimal_regardless_of_construction_type() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();
    // R=20.0 exceeds the 17.6 threshold. The sentinel would discard the
    // WoodStud filter, so it fails closed by default and only clamps under
    // the explicit legacy policy.
    let err = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, None, Some(20.0))
        .expect_err("a filtered minimal-R request must fail closed");
    assert!(matches!(err, EnvelopeLookupError::HighRFilterBypass { .. }));

    let result = lut
        .lookup_with_policy(
            "Exterior Wall",
            Some("WoodStud"),
            None,
            None,
            Some(20.0),
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("high R with WoodStud should still match Minimal under the legacy policy");
    assert!(
        result.provenance.row.boundary_type.contains("Minimal"),
        "expected Minimal variant, got: {}",
        result.provenance.row.boundary_type
    );
    assert!(
        result.provenance.row.assembly_r_value_m2_k_w > 80.0,
        "expected high R-value for Minimal, got: {}",
        result.provenance.row.assembly_r_value_m2_k_w
    );
    assert!(matches!(
        result.provenance.selection,
        RowSelection::HighRMinimalFallback {
            requested_r_m2_k_w: 20.0,
            clamped_target_r_m2_k_w: 88.0,
            ref bypassed_filters,
        } if bypassed_filters == &[(LutFilterColumn::ConstructionType, "WoodStud".to_string())]
    ));
}

// ── Lookup policy and provenance ─────────────────────────────────────────────

/// A filter value no row carries must not silently fail open: the default
/// policy reports the unmatched filter, and the relaxed policy records the
/// miss and keeps the wider candidate set.
#[test]
fn unmatched_construction_filter_fails_closed_and_relaxes_under_policy() {
    let dir = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,R-13,2.2900\n\
         Exterior Wall,ConcreteMasonryUnit,,ConcreteMasonryUnit,R-7,1.6000\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n\
         Exterior Wall,ConcreteMasonryUnit,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    for r_hint in [None, Some(1.6)] {
        let err = lut
            .lookup("Exterior Wall", Some("SteelStud"), None, None, r_hint)
            .expect_err("an unmatched construction filter must not fail open");
        match err {
            EnvelopeLookupError::UnmatchedFilter {
                column,
                requested,
                available_in_scope,
                matched_filters,
                ..
            } => {
                assert_eq!(column, LutFilterColumn::ConstructionType);
                assert_eq!(requested, "SteelStud");
                assert_eq!(
                    available_in_scope,
                    vec!["ConcreteMasonryUnit".to_string(), "WoodStud".to_string()],
                    "available values must be sorted and unique"
                );
                assert!(matched_filters.is_empty());
            }
            other => panic!("expected UnmatchedFilter, got {other:?}"),
        }
    }

    for r_hint in [None, Some(1.6)] {
        let result = lut
            .lookup_with_policy(
                "Exterior Wall",
                Some("SteelStud"),
                None,
                None,
                r_hint,
                LutFilterPolicy::RelaxAndWarn,
            )
            .expect("the relaxed policy keeps the wider candidate set");
        assert!(
            matches!(
                result.provenance.filter_outcomes.as_slice(),
                [FilterOutcome::NoMatch {
                    column: LutFilterColumn::ConstructionType,
                    requested,
                    available_in_scope,
                }]
                    if requested == "SteelStud"
                        && available_in_scope == &["ConcreteMasonryUnit".to_string(), "WoodStud".to_string()]
            ),
            "got {:?}",
            result.provenance.filter_outcomes
        );
        assert_eq!(result.provenance.row.boundary_type, "ConcreteMasonryUnit");
        match (r_hint, &result.provenance.selection) {
            (None, RowSelection::AmbiguousLastRow { candidate_rows }) => {
                assert_eq!(candidate_rows.len(), 2);
            }
            (
                Some(target),
                RowSelection::NearestR {
                    target_r_m2_k_w,
                    delta_r_m2_k_w,
                    tied_rows,
                },
            ) => {
                assert_eq!(*target_r_m2_k_w, target);
                assert!((*delta_r_m2_k_w - 0.1585).abs() < f64::EPSILON);
                assert_eq!(tied_rows.len(), 1);
                assert_eq!(tied_rows[0].boundary_type, "ConcreteMasonryUnit");
            }
            other => panic!("unexpected selection for R hint {r_hint:?}: {other:?}"),
        }
    }
}

/// A later filter reports values from the rows left by earlier filters, not
/// from the whole boundary-name group, and retains the filters that did match.
#[test]
fn unmatched_filter_reports_the_current_progressive_scope() {
    let dir = scratch_lut_dir(
        "Exterior Wall,WoodBrick,brick,WoodStud,R-13,2.2900\n\
         Exterior Wall,WoodVinyl,vinyl,WoodStud,R-19,3.5000\n\
         Exterior Wall,ConcreteStucco,stucco,ConcreteMasonryUnit,R-7,1.6000\n",
        "Exterior Wall,WoodBrick,2.2900,10.0\n\
         Exterior Wall,WoodVinyl,3.5000,10.0\n\
         Exterior Wall,ConcreteStucco,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let err = lut
        .lookup(
            "Exterior Wall",
            Some("WoodStud"),
            Some("stucco"),
            None,
            None,
        )
        .expect_err("stucco is unavailable within the WoodStud scope");
    match err {
        EnvelopeLookupError::UnmatchedFilter {
            column,
            available_in_scope,
            matched_filters,
            ..
        } => {
            assert_eq!(column, LutFilterColumn::FinishType);
            assert_eq!(available_in_scope, vec!["brick", "vinyl"]);
            assert_eq!(
                matched_filters,
                vec![(LutFilterColumn::ConstructionType, "WoodStud".to_string())]
            );
        }
        other => panic!("expected UnmatchedFilter, got {other:?}"),
    }

    let result = lut
        .lookup_with_policy(
            "Exterior Wall",
            Some("WoodStud"),
            Some("stucco"),
            None,
            None,
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy retains the current WoodStud scope");
    assert_eq!(result.provenance.row.boundary_type, "WoodVinyl");
    assert!(matches!(
        result.provenance.filter_outcomes.as_slice(),
        [
            FilterOutcome::Matched {
                column: LutFilterColumn::ConstructionType,
                remaining_rows: 2,
                ..
            },
            FilterOutcome::NoMatch {
                column: LutFilterColumn::FinishType,
                available_in_scope,
                ..
            }
        ] if available_in_scope == &["brick".to_string(), "vinyl".to_string()]
    ));
}

/// An appended row reusing `(Boundary Name, Boundary Type)` replaces the
/// earlier row in both policies, with and without an R hint, and records the
/// row it shadowed.
#[test]
fn appended_same_key_row_replaces_earlier_row_in_both_policies() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard,,WoodStud,R-13,2.2900\n\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\n",
        "Exterior Wall,Standard,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        for r_hint in [None, Some(1.6)] {
            let result = lut
                .lookup_with_policy(
                    "Exterior Wall",
                    Some("WoodStud"),
                    None,
                    None,
                    r_hint,
                    policy,
                )
                .expect("the appended overlay row wins");
            assert_eq!(result.provenance.row.csv_line, 3);
            assert_eq!(result.provenance.row.assembly_r_value_m2_k_w, 3.7000);
            match &result.provenance.selection {
                RowSelection::OverlayLastRow { shadowed_rows } => {
                    assert_eq!(shadowed_rows.len(), 1);
                    assert_eq!(shadowed_rows[0].csv_line, 2);
                }
                other => panic!("expected OverlayLastRow, got {other:?}"),
            }
        }
    }

    // An explicit R-13 filter still selects the first row uniquely.
    let result = lut
        .lookup("Exterior Wall", None, None, Some("R-13"), None)
        .expect("the R-13 filter matches the first row");
    assert_eq!(result.provenance.row.csv_line, 2);
    assert_eq!(result.provenance.row.assembly_r_value_m2_k_w, 2.2900);
    assert_eq!(result.provenance.selection, RowSelection::ExactSingleRow);
}

/// Every filter column matches ASCII case-insensitively under both policies.
#[test]
fn filters_match_case_insensitively_across_all_three_columns() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard,WoodSiding,WoodStud,R-13,2.2900\n",
        "Exterior Wall,Standard,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let result = lut
            .lookup_with_policy(
                "Exterior Wall",
                Some("woodstud"),
                Some("woodsiding"),
                Some("r-13"),
                None,
                policy,
            )
            .expect("ASCII case-insensitive filters match");
        let matched: Vec<LutFilterColumn> = result
            .provenance
            .filter_outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                FilterOutcome::Matched { column, .. } => Some(*column),
                _ => None,
            })
            .collect();
        assert_eq!(
            matched,
            vec![
                LutFilterColumn::ConstructionType,
                LutFilterColumn::FinishType,
                LutFilterColumn::InsulationDetails
            ]
        );
    }
}

/// A filter naming a column every candidate leaves blank is unused, not a
/// miss, and succeeds cleanly in both policies.
#[test]
fn unused_filter_column_succeeds_with_column_unused_in_both_policies() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard,,WoodStud,,2.2900\n",
        "Exterior Wall,Standard,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let result = lut
            .lookup_with_policy(
                "Exterior Wall",
                None,
                Some("any finish"),
                None,
                None,
                policy,
            )
            .expect("a filter on an all-blank column is unused, not a miss");
        assert_eq!(
            result.provenance.filter_outcomes,
            vec![FilterOutcome::ColumnUnused {
                column: LutFilterColumn::FinishType,
                provided: "any finish".to_string(),
            }]
        );
        assert_eq!(result.provenance.selection, RowSelection::ExactSingleRow);

        let blank = lut
            .lookup_with_policy(
                "Exterior Wall",
                Some(""),
                Some(" \t"),
                Some("\n"),
                None,
                policy,
            )
            .expect("blank optional filters are ignored");
        assert!(blank.provenance.filter_outcomes.is_empty());
        assert_eq!(blank.provenance.selection, RowSelection::ExactSingleRow);
    }
}

/// Whether a column is unused is evaluated within the rows left by earlier
/// filters, even when rows outside that scope carry values in the column.
#[test]
fn unused_filter_column_is_determined_in_the_current_progressive_scope() {
    let dir = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,,2.2900\n\
         Exterior Wall,ConcreteStucco,stucco,ConcreteMasonryUnit,,1.6000\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n\
         Exterior Wall,ConcreteStucco,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let result = lut
            .lookup_with_policy(
                "Exterior Wall",
                Some("WoodStud"),
                Some("stucco"),
                None,
                None,
                policy,
            )
            .expect("the WoodStud scope leaves finish type unused");
        assert_eq!(result.provenance.row.boundary_type, "WoodStud");
        assert!(matches!(
            result.provenance.filter_outcomes.as_slice(),
            [
                FilterOutcome::Matched {
                    column: LutFilterColumn::ConstructionType,
                    remaining_rows: 1,
                    ..
                },
                FilterOutcome::ColumnUnused {
                    column: LutFilterColumn::FinishType,
                    provided,
                }
            ] if provided == "stucco"
        ));
    }
}

/// Distinct `boundary_type`s with no R hint cannot be chosen between: the
/// default policy fails closed and the relaxed policy keeps the last row.
#[test]
fn distinct_rows_without_an_r_hint_are_ambiguous() {
    let dir = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,,2.2900\n\
         Exterior Wall,ConcreteMasonryUnit,,ConcreteMasonryUnit,,1.6000\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n\
         Exterior Wall,ConcreteMasonryUnit,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let err = lut
        .lookup("Exterior Wall", None, None, None, None)
        .expect_err("two distinct constructions with no R hint are ambiguous");
    match err {
        EnvelopeLookupError::AmbiguousRows {
            r_hint,
            candidate_rows,
            ..
        } => {
            assert_eq!(r_hint, None);
            assert_eq!(candidate_rows.len(), 2);
        }
        other => panic!("expected AmbiguousRows, got {other:?}"),
    }

    let result = lut
        .lookup_with_policy(
            "Exterior Wall",
            None,
            None,
            None,
            None,
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy keeps the last row");
    assert_eq!(result.provenance.row.boundary_type, "ConcreteMasonryUnit");
    assert!(matches!(
        result.provenance.selection,
        RowSelection::AmbiguousLastRow { .. }
    ));
}

/// Nearest-R tied rows that are physically equivalent are not ambiguous: the
/// first tied CSV row is preserved and both policies succeed.
#[test]
fn equivalent_nearest_r_tie_succeeds_in_both_policies_preserving_the_first_row() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard-A,,WoodStud,,1.6796502604\n\
         Exterior Wall,Standard-B,,WoodStud,,1.6796502604\n",
        "Exterior Wall,Standard-A,0.8,10.0\n\
         Exterior Wall,Standard-A,0.8796502604,12.0\n\
         Exterior Wall,Standard-B,0.8,10.0\n\
         Exterior Wall,Standard-B,0.8796502604,12.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let result = lut
            .lookup_with_policy("Exterior Wall", None, None, None, Some(2.0), policy)
            .expect("physically equivalent tied rows are not ambiguous");
        assert_eq!(result.provenance.row.boundary_type, "Standard-A");
        match &result.provenance.selection {
            RowSelection::NearestR { tied_rows, .. } => {
                assert_eq!(tied_rows.len(), 2);
                assert_eq!(tied_rows[0].boundary_type, "Standard-A");
                assert_eq!(tied_rows[1].boundary_type, "Standard-B");
            }
            other => panic!("expected NearestR, got {other:?}"),
        }
    }
}

/// Nearest-R tied rows whose material stacks differ are ambiguous: the
/// default policy fails closed and the relaxed policy keeps the first row.
#[test]
fn physically_different_nearest_r_tie_is_ambiguous() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard-A,,WoodStud,,1.6796502604\n\
         Exterior Wall,Standard-B,,WoodStud,,1.6796502604\n",
        "Exterior Wall,Standard-A,0.8,10.0\n\
         Exterior Wall,Standard-B,1.2,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let err = lut
        .lookup("Exterior Wall", None, None, None, Some(2.0))
        .expect_err("tied rows with different material stacks are ambiguous");
    match err {
        EnvelopeLookupError::AmbiguousRows {
            r_hint,
            candidate_rows,
            ..
        } => {
            assert_eq!(r_hint, Some(2.0));
            assert_eq!(candidate_rows.len(), 2);
        }
        other => panic!("expected AmbiguousRows, got {other:?}"),
    }

    let result = lut
        .lookup_with_policy(
            "Exterior Wall",
            None,
            None,
            None,
            Some(2.0),
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy keeps the first tied row");
    assert_eq!(result.provenance.row.boundary_type, "Standard-A");
    assert!(matches!(
        result.provenance.selection,
        RowSelection::AmbiguousRTie { .. }
    ));
}

/// Physical equivalence at a nearest-R tie includes the raw assembly R bits,
/// thickness, and layer order, not merely equal resistance and capacitance.
#[test]
fn nearest_r_tie_equivalence_checks_raw_r_thickness_and_layer_order() {
    const HEADER: &str =
        "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K),Thickness (m)\n";
    let cases = [
        (
            "different raw assembly R values",
            "Exterior Wall,Standard-A,,WoodStud,,1.0000\n\
             Exterior Wall,Standard-B,,WoodStud,,3.0000\n",
            "Exterior Wall,Standard-A,0.8,10.0,0.1\n\
             Exterior Wall,Standard-B,0.8,10.0,0.1\n",
            2.1585,
        ),
        (
            "different material thicknesses",
            "Exterior Wall,Standard-A,,WoodStud,,1.6796502604\n\
             Exterior Wall,Standard-B,,WoodStud,,1.6796502604\n",
            "Exterior Wall,Standard-A,0.8,10.0,0.1\n\
             Exterior Wall,Standard-B,0.8,10.0,0.2\n",
            2.0,
        ),
        (
            "different material layer order",
            "Exterior Wall,Standard-A,,WoodStud,,1.6796502604\n\
             Exterior Wall,Standard-B,,WoodStud,,1.6796502604\n",
            "Exterior Wall,Standard-A,0.8,10.0,0.1\n\
             Exterior Wall,Standard-A,0.8796502604,12.0,0.2\n\
             Exterior Wall,Standard-B,0.8796502604,12.0,0.2\n\
             Exterior Wall,Standard-B,0.8,10.0,0.1\n",
            2.0,
        ),
    ];

    for (description, boundary_types, materials, target_r) in cases {
        let dir = scratch_lut_dir(boundary_types, "");
        std::fs::write(
            dir.path().join("Envelope Materials.csv"),
            format!("{HEADER}{materials}"),
        )
        .expect("write materials with thickness");
        let lut = EnvelopeLookup::load(dir.path()).unwrap();

        let err = lut
            .lookup("Exterior Wall", None, None, None, Some(target_r))
            .expect_err(description);
        assert!(
            matches!(
                err,
                EnvelopeLookupError::AmbiguousRows {
                    r_hint: Some(value),
                    ref candidate_rows,
                    ..
                } if value == target_r && candidate_rows.len() == 2
            ),
            "{description}: {err:?}"
        );

        let result = lut
            .lookup_with_policy(
                "Exterior Wall",
                None,
                None,
                None,
                Some(target_r),
                LutFilterPolicy::RelaxAndWarn,
            )
            .expect("the relaxed policy selects the first physically different tied row");
        assert_eq!(result.provenance.row.boundary_type, "Standard-A");
        assert!(
            matches!(
                result.provenance.selection,
                RowSelection::AmbiguousRTie { ref tied_rows, .. } if tied_rows.len() == 2
            ),
            "{description}: {:?}",
            result.provenance.selection
        );
    }
}

/// The minimal-R sentinel runs after progressive filtering and before the
/// single-row match: a matched filter is never silently discarded, while an
/// unused column or a filter-free query still selects the minimal row.
#[test]
fn high_r_sentinel_runs_after_filtering_and_before_single_row_selection() {
    // A single WoodStud row: the matched filter must still reject the
    // sentinel rather than being shadowed by the single-row branch.
    let single = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,,2.2900\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(single.path()).unwrap();
    let err = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, None, Some(20.0))
        .expect_err("the sentinel must run before the single-row match");
    assert!(matches!(err, EnvelopeLookupError::HighRFilterBypass { .. }));

    // A filter on an all-blank column is unused, so the sentinel is allowed.
    let unused = scratch_lut_dir(
        "Exterior Wall,Standard,,,,2.2900\n",
        "Exterior Wall,Standard,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(unused.path()).unwrap();
    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, None, Some(20.0))
        .expect("an unused filter column does not bypass a real filter");
    assert!(matches!(
        result.provenance.selection,
        RowSelection::HighRMinimalFallback { .. }
    ));

    // A filter-free minimal-R request is allowed in both policies.
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let result = lut
            .lookup_with_policy("Exterior Wall", None, None, None, Some(20.0), policy)
            .expect("a filter-free minimal-R request selects the minimal row");
        assert!(matches!(
            result.provenance.selection,
            RowSelection::HighRMinimalFallback { .. }
        ));
    }

    // An unmatched filter is reported before the sentinel can trigger.
    let two = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,,2.2900\n\
         Exterior Wall,ConcreteMasonryUnit,,ConcreteMasonryUnit,,1.6000\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n\
         Exterior Wall,ConcreteMasonryUnit,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(two.path()).unwrap();
    let err = lut
        .lookup("Exterior Wall", Some("SteelStud"), None, None, Some(20.0))
        .expect_err("the unmatched filter is reported before the sentinel");
    assert!(matches!(err, EnvelopeLookupError::UnmatchedFilter { .. }));

    let result = lut
        .lookup_with_policy(
            "Exterior Wall",
            Some("SteelStud"),
            None,
            None,
            Some(20.0),
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy records the miss before applying the sentinel");
    assert!(matches!(
        result.provenance.filter_outcomes.as_slice(),
        [FilterOutcome::NoMatch {
            column: LutFilterColumn::ConstructionType,
            requested,
            ..
        }] if requested == "SteelStud"
    ));
    assert!(matches!(
        result.provenance.selection,
        RowSelection::HighRMinimalFallback {
            requested_r_m2_k_w: 20.0,
            clamped_target_r_m2_k_w: 88.0,
            ref bypassed_filters,
        } if bypassed_filters.is_empty()
    ));
}

/// A winning row with no material stack fails closed in both policies.
#[test]
fn missing_materials_fail_closed_in_both_policies() {
    let dir = scratch_lut_dir("Exterior Wall,WoodStud,,WoodStud,,2.2900\n", "");
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        let err = lut
            .lookup_with_policy("Exterior Wall", None, None, None, None, policy)
            .expect_err("a row with no material stack must fail closed");
        assert!(matches!(err, EnvelopeLookupError::MissingMaterials { .. }));
    }
}

/// A non-finite declared assembly R-value fails closed in both policies.
#[test]
fn non_finite_r_value_fails_closed_in_both_policies() {
    let dir = scratch_lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,,2.2900\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    for policy in [LutFilterPolicy::FailClosed, LutFilterPolicy::RelaxAndWarn] {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = lut
                .lookup_with_policy("Exterior Wall", None, None, None, Some(value), policy)
                .expect_err("a non-finite assembly R-value must fail closed");
            match err {
                EnvelopeLookupError::InvalidRValue {
                    value: reported, ..
                } => {
                    assert_eq!(reported.to_bits(), value.to_bits());
                }
                other => panic!("expected InvalidRValue, got {other:?}"),
            }
        }
    }
}

/// `csv_line` is the row's physical 1-based line, unaffected by a preceding
/// record whose quoted field contains newlines.
#[test]
fn csv_line_is_physical_even_across_quoted_newlines() {
    let dir = scratch_lut_dir(
        "Exterior Wall,\"Standard\nWith Newline\",,WoodStud,,2.2900\n\
         Exterior Wall,Standard,,WoodStud,,3.7000\n",
        "Exterior Wall,Standard,3.7000,10.0\n\
         Exterior Wall,\"Standard\nWith Newline\",2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();
    let err = lut
        .lookup("Exterior Wall", None, None, None, None)
        .expect_err("two distinct boundary types with no R hint are ambiguous");
    match err {
        EnvelopeLookupError::AmbiguousRows { candidate_rows, .. } => {
            let lines: Vec<u64> = candidate_rows.iter().map(|row| row.csv_line).collect();
            assert_eq!(lines, vec![2, 4]);
        }
        other => panic!("expected AmbiguousRows, got {other:?}"),
    }
}

/// The shipped construction tables are CRLF: `csv_line` stays the row's
/// physical 1-based line there too (the csv crate's own position counter
/// lags one terminator behind on CRLF rows, because a \r\n pair's \n is
/// consumed by the next record's read).
#[test]
fn csv_line_is_physical_on_crlf_tables() {
    let dir = scratch_lut_dir(
        "Exterior Wall,\"Standard\r\nWith Newline\",,WoodStud,,2.2900\r\n\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\r\n",
        "Exterior Wall,Standard,2.2900,10.0\r\n\
         Exterior Wall,Standard,3.7000,10.0\r\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    // The quoted-newline row spans physical lines 2 and 3; the R-21 row is
    // physical line 4.
    let err = lut
        .lookup("Exterior Wall", None, None, None, None)
        .expect_err("two distinct boundary types with no R hint are ambiguous");
    match err {
        EnvelopeLookupError::AmbiguousRows { candidate_rows, .. } => {
            let lines: Vec<u64> = candidate_rows.iter().map(|row| row.csv_line).collect();
            assert_eq!(lines, vec![2, 4]);
        }
        other => panic!("expected AmbiguousRows, got {other:?}"),
    }

    // The appended-style second row is selected at its physical line.
    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, Some("R-21"), None)
        .expect("the R-21 row matches");
    assert_eq!(result.provenance.row.csv_line, 4);
}

/// A custom table may use CR record terminators, which the CSV reader accepts
/// alongside LF and CRLF. Physical line provenance covers that encoding too.
#[test]
fn csv_line_is_physical_on_cr_only_tables() {
    let dir = scratch_lut_dir("", "Exterior Wall,Standard,3.7000,10.0\n");
    let source = format!(
        "{}Exterior Wall,Standard,,WoodStud,R-13,2.2900\r\r\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\r",
        BOUNDARY_TYPES_HEADER.replace('\n', "\r")
    );
    std::fs::write(dir.path().join("Envelope Boundary Types.csv"), source)
        .expect("write CR-only boundary types CSV");
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, Some("R-21"), None)
        .expect("the R-21 row matches");

    // Header line 1, the R-13 row line 2, an empty line 3, then R-21 on line 4.
    assert_eq!(result.provenance.row.csv_line, 4);
}

/// Empty lines are skipped records, and on a CRLF table the reader consumes
/// their terminators with the next record's read: `csv_line` still names the
/// row's physical line.
#[test]
fn csv_line_skips_empty_lines_on_crlf_tables() {
    let dir = scratch_lut_dir(
        "Exterior Wall,Standard,,WoodStud,R-13,2.2900\r\n\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\r\n",
        "Exterior Wall,Standard,2.2900,10.0\r\n",
    );
    let path = dir.path().join("Envelope Boundary Types.csv");
    let with_blanks = "Exterior Wall,Standard,,WoodStud,R-13,2.2900\r\n\r\n\r\n\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\r\n";
    std::fs::write(&path, format!("{BOUNDARY_TYPES_HEADER}{with_blanks}"))
        .expect("rewrite boundary types CSV");
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, Some("R-21"), None)
        .expect("the R-21 row matches");
    // Header line 1, the R-13 row line 2, two empty lines 3 and 4, the
    // R-21 row line 5.
    assert_eq!(result.provenance.row.csv_line, 5);
}

// ── CSV data integrity ──────────────────────────────────────────────────────

/// Regression test: column 9 (0-indexed; column 10 1-indexed) header
/// must read `Specific Heat (J/kg-K)` after the fix for T-0268.
/// The original header `Specific Heat (kJ/kg-K)` was mislabeled — the
/// actual values in that column are in J/kg-K, not kJ/kg-K.
#[test]
fn specific_heat_column_9_header_is_j_per_kg_k() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_path(&path)
        .expect("open CSV");
    let headers = rdr.headers().expect("read headers");
    let col9 = headers.get(9).expect("column 9 exists");
    assert_eq!(
        col9, "Specific Heat (J/kg-K)",
        "column 9 header must read 'Specific Heat (J/kg-K)' after T-0268 fix"
    );
}

/// Verify that specific heat of GYPSUM BOARD in the envelope materials
/// CSV matches the ASHRAE literature value (~837 J/(kg·K)) within 1%.
/// ASHRAE HoF 2021 Ch.26 Table 4 lists gypsum specific heat at 837 J/(kg·K).
#[test]
fn gypsum_board_specific_heat_matches_ashrae_literature() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_path(&path)
        .expect("open CSV");
    let headers = rdr.headers().expect("read headers").clone();

    // Column 13 (0-indexed) / 14 (1-indexed) = "Specific Heat (J/kg-K)"
    // — the original J/kg-K column where gypsum's value lives.
    let j_col_idx = headers
        .iter()
        .enumerate()
        .filter(|(_, h)| *h == "Specific Heat (J/kg-K)")
        .map(|(i, _)| i)
        .last()
        .expect("should find column 'Specific Heat (J/kg-K)'");

    for result in rdr.records() {
        let record = result.expect("valid CSV row");
        let material = record.get(5).unwrap_or(""); // Material Name col 6 (1-idx)
        if material.to_uppercase().contains("GYPSUM BOARD") {
            let cp_str = record.get(j_col_idx).unwrap_or("");
            if cp_str.is_empty() {
                continue;
            }
            let cp: f64 = cp_str.parse().expect("parse specific heat");
            let expected = 837.0;
            let tolerance = expected * 0.01; // 1%
            assert!(
                (cp - expected).abs() <= tolerance,
                "GYPSUM BOARD specific heat {} J/kg-K differs from ASHRAE literature value {} by more than 1%",
                cp,
                expected
            );
            return;
        }
    }
    panic!("GYPSUM BOARD row not found in Envelope Materials.csv");
}

/// Verify R = t/k consistency for all STUD AND CAVITY material rows.
///
/// STUD AND CAVITY materials are composites whose t and k represent
/// effective properties from a parallel-path model. R must equal t/k for
/// these rows because the simulation reads R from the CSV and any
/// discordance produces physically inconsistent results.
///
/// Non-STUD-AND-CAVITY rows may have R values rounded or independently
/// sourced and are not checked at 1e-3 tolerance here — those R values
/// may have independent physical justification (e.g. ASHRAE Handbook tables)
/// and changing them would alter simulation outputs without verified physical basis.
#[test]
fn stud_and_cavity_rows_satisfy_r_equals_t_over_k() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::Reader::from_path(&path).expect("open CSV");
    let headers = rdr.headers().expect("read headers").clone();

    let t_idx = headers
        .iter()
        .position(|h| h == "Thickness (m)")
        .expect("Thickness (m) column");
    let k_idx = headers
        .iter()
        .position(|h| h == "Conductivity (W/m-K)")
        .expect("Conductivity (W/m-K) column");
    let r_idx = headers
        .iter()
        .position(|h| h == "Resistance (m^2-K/W)")
        .expect("Resistance (m^2-K/W) column");
    let mat_idx = headers
        .iter()
        .position(|h| h == "Material Name")
        .expect("Material Name column");

    let mut failures: Vec<String> = Vec::new();
    for (i, result) in rdr.records().enumerate() {
        let record = result.expect("valid CSV row");
        let material = record.get(mat_idx).unwrap_or("");
        if !material.contains("STUD AND CAVITY") {
            continue;
        }

        let t_str = record.get(t_idx).unwrap_or("");
        let k_str = record.get(k_idx).unwrap_or("");
        let r_str = record.get(r_idx).unwrap_or("");

        if t_str.is_empty() || k_str.is_empty() || r_str.is_empty() {
            continue;
        }
        let t: f64 = match t_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let k: f64 = match k_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let r: f64 = match r_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };

        if t <= 0.0 || k <= 0.0 {
            continue;
        }

        let r_computed = t / k;
        let rel_err = (r - r_computed).abs() / r_computed.max(f64::EPSILON);
        if rel_err >= 1e-3 {
            let line = i + 2;
            failures.push(format!(
                "Line {line}: {material}: R={r} does not match t/k={r_computed:.6} (rel_err={rel_err:.4})"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} STUD AND CAVITY rows fail R = t/k within 1e-3:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Regression: the three STUD AND CAVITY rows that had discordant R/k values
/// (T-0269) now satisfy R = t/k.
#[test]
fn minimal_stud_and_cavity_rows_satisfy_r_equals_t_over_k() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::Reader::from_path(&path).expect("open CSV");

    let mut found_ceiling = false;
    let mut found_attic_wall = false;
    let mut found_exterior_wall = false;

    for result in rdr.records() {
        let record = result.expect("valid CSV row");
        let boundary = record.get(0).unwrap_or("");
        let boundary_type = record.get(1).unwrap_or("");
        let material = record.get(5).unwrap_or("");
        let t_str = record.get(6).unwrap_or("");
        let k_str = record.get(7).unwrap_or("");
        let r_str = record.get(10).unwrap_or("");

        if !material.contains("STUD AND CAVITY") || boundary_type != "Minimal" {
            continue;
        }
        if t_str.is_empty() || k_str.is_empty() || r_str.is_empty() {
            continue;
        }

        let t: f64 = t_str.parse().expect("parse thickness");
        let k: f64 = k_str.parse().expect("parse conductivity");
        let r: f64 = r_str.parse().expect("parse resistance");

        if t <= 0.0 || k <= 0.0 {
            continue;
        }

        let r_computed = t / k;
        let rel_err = (r - r_computed).abs() / r_computed.max(f64::EPSILON);
        assert!(
            rel_err < 1e-3,
            "{} / {} / {}: R={} does not match t/k={} (rel_err={:.4})",
            boundary,
            boundary_type,
            material,
            r,
            r_computed,
            rel_err
        );

        match (boundary, material) {
            ("Attic Floor", "CEILING STUD AND CAVITY") => found_ceiling = true,
            ("Attic Wall", "WALL STUD AND CAVITY") => found_attic_wall = true,
            ("Exterior Wall", "WALL STUD AND CAVITY") => found_exterior_wall = true,
            _ => {}
        }
    }

    assert!(
        found_ceiling,
        "did not find Attic Floor Minimal CEILING STUD AND CAVITY"
    );
    assert!(
        found_attic_wall,
        "did not find Attic Wall Minimal WALL STUD AND CAVITY"
    );
    assert!(
        found_exterior_wall,
        "did not find Exterior Wall Minimal WALL STUD AND CAVITY"
    );
}

// ── Envelope Boundaries.csv loading ─────────────────────────────────────────

/// Verify that `Envelope Boundaries.csv` loads successfully and produces
/// known correct entries in the resolved name map.
#[test]
fn envelope_boundaries_csv_loads_successfully() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).expect("load LUT");

    // Spot-check several known entries from the CSV.
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Exterior Wall")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Roof,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Roof")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Slab,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Ground),
            None,
        ),
        Some("Floor")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::FoundationWall,
            Some(&ZoneType::Foundation),
            Some(&ZoneType::Ground),
            None,
        ),
        Some("Foundation Wall")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::RimJoist,
            Some(&ZoneType::Foundation),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Rim Joist")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Attic),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Attic Wall")
    );
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Floor,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Raised Floor")
    );
}

/// Verify that the CSV-derived boundary names match the hardcoded mapping
/// for every combination where both produce a result.
#[test]
fn csv_names_match_hardcoded_names() {
    use hares_input::hpxml::building::{BoundaryType, ZoneType};

    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).expect("load LUT");

    let all_zones = [
        ZoneType::Conditioned,
        ZoneType::Attic,
        ZoneType::Garage,
        ZoneType::Foundation,
        ZoneType::Outdoor,
        ZoneType::Ground,
        ZoneType::Adjacent,
    ];
    let all_bts = [
        BoundaryType::Wall,
        BoundaryType::Roof,
        BoundaryType::Floor,
        BoundaryType::Window,
        BoundaryType::Door,
        BoundaryType::FoundationWall,
        BoundaryType::RimJoist,
        BoundaryType::Slab,
    ];

    // Window is intentionally excluded: the hardcoded `resolve_boundary_name`
    // returns None for Window boundaries because they use a separate U-factor
    // code path, while the CSV includes "Window" as a valid boundary name.
    // This is a known, intentional divergence — the CSV is correct as a zone
    // mapping; the caller's decision to skip LUT lookup for Windows is a
    // code-path concern, not a mapping concern.
    let mut mismatches = Vec::new();
    for bt in &all_bts {
        if matches!(*bt, BoundaryType::Window | BoundaryType::Skylight) {
            continue;
        }
        for int in &all_zones {
            for ext in &all_zones {
                let csv_name = lut.resolve_name(bt, Some(int), Some(ext), None);
                let hc_name = hares_input::envelope_lut::resolve_boundary_name(
                    bt,
                    Some(int),
                    Some(ext),
                    None,
                );
                match (csv_name, hc_name) {
                    (Some(c), Some(h)) if c != h => {
                        mismatches.push(format!(
                            "({bt:?}, {int:?}, {ext:?}): CSV={c:?}, hardcoded={h:?}"
                        ));
                    }
                    (Some(_), None) | (None, Some(_)) => {
                        mismatches.push(format!(
                            "({bt:?}, {int:?}, {ext:?}): one has result, other doesn't"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    if !mismatches.is_empty() {
        // Sort for deterministic output.
        mismatches.sort();
        panic!(
            "{} mismatches between CSV-derived and hardcoded boundary names:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }
}

/// Regression: editing a zone label in `Envelope Boundaries.csv` changes
/// the resolved boundary name.
#[test]
fn csv_edit_changes_resolved_boundary_name() {
    let dir = tempfile::tempdir().expect("create temp dir");

    // Copy the two required CSVs
    let env_dir = defaults_envelope_dir();
    for file_name in &["Envelope Boundary Types.csv", "Envelope Materials.csv"] {
        std::fs::copy(env_dir.join(file_name), dir.path().join(file_name))
            .expect("copy required CSV");
    }

    // Write a minimal Boundaries.csv with a known entry.
    let boundaries_content = "\
Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label
Exterior Wall,EW,EXT,LIV
Garage Wall,GW,EXT,GAR
";
    let boundaries_path = dir.path().join("Envelope Boundaries.csv");
    std::fs::write(&boundaries_path, boundaries_content).expect("write CSV");

    let lut = EnvelopeLookup::load(dir.path()).expect("load LUT");

    // Garage Wall should resolve from CSV
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Garage),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Garage Wall")
    );

    // Now edit the CSV — change the boundary name for EXT/GAR from
    // "Garage Wall" to "Attic Wall" (still recognized by the classifier).
    let boundaries_content_v2 = "\
Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label
Exterior Wall,EW,EXT,LIV
Attic Wall,AW,EXT,GAR
";
    std::fs::write(&boundaries_path, boundaries_content_v2).expect("rewrite CSV");

    let lut2 = EnvelopeLookup::load(dir.path()).expect("reload LUT");
    assert_eq!(
        lut2.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Garage),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Attic Wall"),
        "CSV edit should change the resolved name"
    );
}

/// A party mapping loaded from the CSV takes precedence over the hardcoded
/// party name, just as an ordinary mapping does.
#[test]
fn party_csv_mapping_precedes_the_hardcoded_party_name() {
    let dir = defaults_envelope_dir();
    let path = dir.join("Envelope Boundaries.csv");
    let content = "\
Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label
Adjacent Attic Wall,party,LIV,LIV
";
    let lut = EnvelopeLookup::load_with_swap(&dir, Some((&path, content)))
        .expect("the swapped boundaries CSV loads");

    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Adjacent),
            None,
        ),
        Some("Adjacent Attic Wall"),
        "the CSV's party-class mapping must win over the Adjacent Wall fallback"
    );
}

/// Verify that `resolve_name` returns "Window" for Window boundaries
/// (the CSV is the source of truth; callers that skip LUT lookup for
/// Windows do so at the code-path level, not the mapping level).
#[test]
fn resolve_name_returns_window_from_csv() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).expect("load LUT");
    assert_eq!(
        lut.resolve_name(
            &BoundaryType::Window,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Window")
    );
}

/// Verify that `resolve_name` no longer takes a same-zone furniture
/// shortcut: only the conditioned partition wall resolves, every other
/// same-zone pair fails closed (the furniture masses carry explicit names).
#[test]
fn resolve_name_same_zone_pairs_resolve_only_the_partition_wall() {
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).expect("load LUT");
    let conditioned = Some(&ZoneType::Conditioned);
    assert_eq!(
        lut.resolve_name(&BoundaryType::Wall, conditioned, conditioned, None),
        Some("Interior Wall")
    );
    for zone in [
        ZoneType::Conditioned,
        ZoneType::Attic,
        ZoneType::Garage,
        ZoneType::Foundation,
        ZoneType::Outdoor,
        ZoneType::Ground,
        ZoneType::Other("shared space".to_string()),
    ] {
        let z = Some(&zone);
        for boundary_type in [
            BoundaryType::Wall,
            BoundaryType::Floor,
            BoundaryType::Roof,
            BoundaryType::Window,
            BoundaryType::Skylight,
            BoundaryType::Door,
            BoundaryType::FoundationWall,
            BoundaryType::RimJoist,
            BoundaryType::Slab,
            BoundaryType::Other("other".to_string()),
        ] {
            if boundary_type == BoundaryType::Wall && zone == ZoneType::Conditioned {
                continue;
            }
            assert_eq!(
                lut.resolve_name(&boundary_type, z, z, None),
                None,
                "a same-zone {boundary_type:?} {zone:?} pair must fail closed, not take a \
                 furniture row"
            );
        }
    }
}

/// Every party row participates in duplicate-key detection. This proves the
/// rows are indexed rather than merely obtaining the same names from the
/// hardcoded resolver fallback.
#[test]
fn duplicate_keys_are_rejected_for_every_party_boundary_row() {
    let dir = defaults_envelope_dir();
    let path = dir.join("Envelope Boundaries.csv");
    for (name, exterior, interior, boundary_type, orientation) in [
        ("Adjacent Wall", "LIV", "LIV", BoundaryType::Wall, None),
        (
            "Adjacent Attic Wall",
            "ATC",
            "ATC",
            BoundaryType::Wall,
            None,
        ),
        (
            "Adjacent Garage Wall",
            "GAR",
            "GAR",
            BoundaryType::Wall,
            None,
        ),
        (
            "Adjacent Floor",
            "LIV",
            "LIV",
            BoundaryType::Floor,
            Some(FloorOrCeiling::Floor),
        ),
        (
            "Adjacent Ceiling",
            "LIV",
            "LIV",
            BoundaryType::Floor,
            Some(FloorOrCeiling::Ceiling),
        ),
        (
            "Adjacent Foundation Wall",
            "FND",
            "FND",
            BoundaryType::FoundationWall,
            None,
        ),
        (
            "Adjacent Rim Joist",
            "FND",
            "FND",
            BoundaryType::RimJoist,
            None,
        ),
    ] {
        let content = format!(
            "Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label\n\
             {name},row-one,{exterior},{interior}\n\
             {name},row-two,{exterior},{interior}\n"
        );
        let err = EnvelopeLookup::load_with_swap(&dir, Some((&path, &content)))
            .expect_err("a duplicate party key must fail the load");
        match err {
            EnvelopeLutError::DuplicateBoundaryKey {
                key, previous, new, ..
            } => {
                assert_eq!(key.class, BoundarySurfaceClass::Party, "{name}");
                assert_eq!(key.boundary_type, boundary_type, "{name}");
                assert_eq!(key.floor_or_ceiling, orientation, "{name}");
                assert_eq!(previous, name);
                assert_eq!(new, name);
            }
            other => panic!("expected a duplicate key for {name}, got {other:?}"),
        }
    }
}

/// Verify that `Envelope Boundary Types.csv` contains Window assembly rows
/// with physically correct R-values (R = 1/U for typical window U-factors).
/// The rows document reference window thermal performance by vintage; actual
/// window modelling uses the Window struct U-factor path (EnergyPlus Simple
/// Window Model Step 1), not the LUT. This test ensures the data completeness
/// gap is closed and the values are physically plausible.
///
/// ASHRAE HoF 2021 Ch.15 Table 4: typical center-of-glass U-factors.
#[test]
fn window_boundary_type_rows_in_csv() {
    let path = defaults_envelope_dir().join("Envelope Boundary Types.csv");
    let mut rdr = csv::Reader::from_path(&path).expect("open CSV");
    let headers = rdr.headers().expect("read headers").clone();

    let name_idx = headers
        .iter()
        .position(|h| h == "Boundary Name")
        .expect("Boundary Name column");
    let r_idx = headers
        .iter()
        .position(|h| h == "Assembly R Value")
        .expect("Assembly R Value column");

    let mut window_rows: Vec<(String, f64)> = Vec::new();
    for result in rdr.records() {
        let record = result.expect("valid CSV row");
        let name = record.get(name_idx).unwrap_or("");
        if name != "Window" {
            continue;
        }
        // Column 1 is the boundary type (window vintage label).
        let bt = record.get(1).unwrap_or("");
        let r_str = record.get(r_idx).unwrap_or("");
        let r: f64 = r_str.parse().expect("parse Assembly R Value");
        window_rows.push((bt.to_string(), r));
    }

    assert!(
        !window_rows.is_empty(),
        "Envelope Boundary Types.csv must contain Window rows"
    );

    // Verify the four expected vintage rows with physically correct R-values.
    // R = 1/U for each window type; U-factors from ASHRAE HoF 2021 Ch.15.
    let expected: &[(&str, f64)] = &[
        // U ≈ 5.68 W/m²K → R = 1/5.678 = 0.1761 m²K/W
        ("Single-Pane Aluminum", 0.1761),
        // U ≈ 2.89 W/m²K → R = 1/2.890 = 0.3460 m²K/W
        ("Double-Pane Clear", 0.3460),
        // U ≈ 1.77 W/m²K → R = 1/1.770 = 0.5650 m²K/W
        ("Double-Pane Low-E", 0.5650),
        // U ≈ 0.98 W/m²K → R = 1/0.980 = 1.0204 m²K/W
        ("Triple-Pane Low-E", 1.0204),
    ];

    for &(exp_name, exp_r) in expected {
        let found = window_rows.iter().find(|(bt, _)| bt == exp_name);
        assert!(
            found.is_some(),
            "Window row '{}' not found in Boundary Types CSV",
            exp_name
        );
        let (_, actual_r) = found.unwrap();
        let rel_err = (actual_r - exp_r).abs() / exp_r.max(f64::EPSILON);
        assert!(
            rel_err < 1e-3,
            "Window '{}': Assembly R Value {:.6} differs from expected {:.6} (rel_err={:.4})",
            exp_name,
            actual_r,
            exp_r,
            rel_err,
        );
    }
}

// ── Stud cavity R-value monotonicity ─────────────────────────────────────

/// Split a variant label into (prefix, insulation_rank).
fn split_r_variant(variant: &str) -> Option<(&str, u32)> {
    if variant.eq_ignore_ascii_case("Uninsulated") {
        return Some(("", 0));
    }
    if let Some(r_pos) = variant.find("R-") {
        let after_r = &variant[r_pos + 2..];
        let digits_end = after_r
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(after_r.len());
        let digits_str = &after_r[..digits_end];
        if let Ok(rank) = digits_str.parse::<f64>() {
            let int_rank = rank as u32;
            let prefix = &variant[..r_pos];
            return Some((prefix, int_rank));
        }
    }
    None
}

/// Verify that for Foundation Ceiling, Garage Interior Ceiling, and
/// Raised Floor groups (the boundary names fixed in T-0272), the stud
/// cavity R-value increases monotonically with insulation level.
#[test]
fn stud_cavity_r_values_are_monotonic() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::Reader::from_path(&path).expect("open CSV");
    let headers = rdr.headers().expect("read headers").clone();

    let name_idx = headers
        .iter()
        .position(|h| h == "Boundary Name")
        .expect("Boundary Name column");
    let bt_idx = headers
        .iter()
        .position(|h| h == "Boundary Type")
        .expect("Boundary Type column");
    let mat_idx = headers
        .iter()
        .position(|h| h == "Material Name")
        .expect("Material Name column");
    let r_idx = headers
        .iter()
        .position(|h| h == "Resistance (m^2-K/W)")
        .expect("Resistance column");

    let target_names = [
        "Foundation Ceiling",
        "Garage Interior Ceiling",
        "Raised Floor",
    ];

    use std::collections::BTreeMap;
    // (boundary_name, variant_prefix) → rank → resistance
    let mut groups: BTreeMap<(String, String), BTreeMap<u32, f64>> = BTreeMap::new();

    for result in rdr.records() {
        let record = result.expect("valid CSV row");
        let boundary_name = record.get(name_idx).unwrap_or("");
        if !target_names.contains(&boundary_name) {
            continue;
        }
        let material = record.get(mat_idx).unwrap_or("");
        if !material.contains("STUD AND CAVITY") {
            continue;
        }
        let boundary_type = record.get(bt_idx).unwrap_or("");
        let r_str = record.get(r_idx).unwrap_or("");

        if boundary_type.is_empty() || r_str.is_empty() {
            continue;
        }
        let r: f64 = match r_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let (prefix, rank) = match split_r_variant(boundary_type) {
            Some(v) => v,
            None => continue,
        };
        groups
            .entry((boundary_name.to_string(), prefix.to_string()))
            .or_default()
            .insert(rank, r);
    }

    assert!(
        !groups.is_empty(),
        "should find at least one group with STUD AND CAVITY rows in the fixed boundary names"
    );

    let mut failures = Vec::new();
    for ((boundary_name, prefix), variants) in &groups {
        if variants.len() < 2 {
            continue;
        }
        let ordered: Vec<(u32, f64)> = variants.iter().map(|(rank, r)| (*rank, *r)).collect();
        for window in ordered.windows(2) {
            let (prev_rank, prev_r) = window[0];
            let (next_rank, next_r) = window[1];
            if next_r < prev_r {
                failures.push(format!(
                    "{boundary_name} / \"{prefix}\": rank {prev_rank} (R={prev_r:.4}) → rank {next_rank} (R={next_r:.4})"
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} boundary name/prefix groups have non-monotonic stud cavity R-values:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Regression: Foundation Ceiling, Garage Interior Ceiling, and Raised Floor
/// R-38 stud cavity layers have R-values >= their R-19 counterparts.
#[test]
fn r38_stud_cavity_r_gte_r19() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let headers = {
        let mut rdr = csv::Reader::from_path(&path).expect("open CSV");
        rdr.headers().expect("read headers").clone()
    };

    let name_idx = headers
        .iter()
        .position(|h| h == "Boundary Name")
        .expect("Boundary Name column");
    let bt_idx = headers
        .iter()
        .position(|h| h == "Boundary Type")
        .expect("Boundary Type column");
    let mat_idx = headers
        .iter()
        .position(|h| h == "Material Name")
        .expect("Material Name column");
    let r_idx = headers
        .iter()
        .position(|h| h == "Resistance (m^2-K/W)")
        .expect("Resistance column");

    let target_names = [
        "Foundation Ceiling",
        "Garage Interior Ceiling",
        "Raised Floor",
    ];

    for &target_name in &target_names {
        let mut r38_r: Option<f64> = None;
        let mut r19_r: Option<f64> = None;

        let mut rdr2 = csv::Reader::from_path(&path).expect("reopen CSV");
        for result in rdr2.records() {
            let record = result.expect("valid CSV row");
            let boundary_name = record.get(name_idx).unwrap_or("");
            if boundary_name != target_name {
                continue;
            }
            let material = record.get(mat_idx).unwrap_or("");
            if !material.contains("STUD AND CAVITY") {
                continue;
            }
            let boundary_type = record.get(bt_idx).unwrap_or("");
            let r_str = record.get(r_idx).unwrap_or("");
            if r_str.is_empty() {
                continue;
            }
            let r: f64 = r_str.parse().expect("parse resistance");
            if let Some((_, rank)) = split_r_variant(boundary_type) {
                if rank == 38 {
                    r38_r = Some(r);
                }
                if rank == 19 {
                    r19_r = Some(r);
                }
            }
        }

        let r38 = r38_r.unwrap_or_else(|| panic!("{target_name} should have an R-38 variant"));
        let r19 = r19_r.unwrap_or_else(|| panic!("{target_name} should have an R-19 variant"));
        assert!(
            r38 >= r19,
            "{target_name}: R-38 stud cavity R={r38:.4} should be >= R-19 stud cavity R={r19:.4}"
        );
    }
}

/// Verify that no INSULATED stud cavity layer in the fixed boundary names
/// (Foundation Ceiling, Garage Interior Ceiling, Raised Floor) has implausibly
/// high conductivity.
///
/// ASHRAE HoF 2021 Ch.26: still air k ≈ 0.026 W/m·K. An insulated stud
/// cavity typically has k_eff ≈ 0.04–0.10 W/m·K. Values above 0.5 W/m·K
/// for an insulated cavity are physically implausible and indicate the
/// back-calculation forced the layer to act as a thermal short.
#[test]
fn no_insulated_stud_cavity_conductivity_exceeds_plausible_maximum() {
    let path = defaults_envelope_dir().join("Envelope Materials.csv");
    let mut rdr = csv::Reader::from_path(&path).expect("open CSV");
    let headers = rdr.headers().expect("read headers").clone();

    let mat_idx = headers
        .iter()
        .position(|h| h == "Material Name")
        .expect("Material Name column");
    let k_idx = headers
        .iter()
        .position(|h| h == "Conductivity (W/m-K)")
        .expect("Conductivity column");
    let name_idx = headers
        .iter()
        .position(|h| h == "Boundary Name")
        .expect("Boundary Name column");
    let bt_idx = headers
        .iter()
        .position(|h| h == "Boundary Type")
        .expect("Boundary Type column");

    let target_names = [
        "Foundation Ceiling",
        "Garage Interior Ceiling",
        "Raised Floor",
    ];

    let max_plausible_k: f64 = 0.5;
    let mut violations: Vec<String> = Vec::new();

    for result in rdr.records() {
        let record = result.expect("valid CSV row");
        let boundary_name = record.get(name_idx).unwrap_or("");
        if !target_names.contains(&boundary_name) {
            continue;
        }
        let material = record.get(mat_idx).unwrap_or("");
        if !material.contains("STUD AND CAVITY") {
            continue;
        }
        let boundary_type = record.get(bt_idx).unwrap_or("");
        // Skip uninsulated cavities — they naturally have high k.
        if let Some((_, rank)) = split_r_variant(boundary_type)
            && rank == 0
        {
            continue;
        }
        let k_str = record.get(k_idx).unwrap_or("");
        if k_str.is_empty() {
            continue;
        }
        let k: f64 = k_str.parse().expect("parse conductivity");
        if k > max_plausible_k {
            violations.push(format!(
                "{boundary_name} / {boundary_type} / {material}: k={k:.5} W/m·K > {max_plausible_k}"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "{} insulated STUD AND CAVITY layers in fixed boundary names exceed plausible maximum conductivity {} W/m·K:\n{}",
        violations.len(),
        max_plausible_k,
        violations.join("\n")
    );
}

// ── T-0274: Foundation Wall (Walkout) zone mapping ───────────────────────────

#[test]
fn foundation_wall_walkout_resolves_correct_boundary_name() {
    // A Wall between Foundation and Outdoor represents a walkout basement wall
    // exposed to ambient air. It must return "Foundation Wall (Walkout)", not
    // "Exterior Wall" (which has wood-framed thermal properties).
    let name = resolve_boundary_name(
        &BoundaryType::Wall,
        Some(&ZoneType::Foundation),
        Some(&ZoneType::Outdoor),
        None,
    );
    assert_eq!(name, Some("Foundation Wall (Walkout)"));
}

#[test]
fn foundation_wall_walkout_lookup_returns_concrete_assemblies() {
    // Regression: the walkout foundation wall lookup must return concrete-based
    // assemblies with high thermal mass (capacitance > 200 kJ/m²·K), not
    // wood-framed assemblies that are inappropriate for foundation construction.
    let lut = EnvelopeLookup::load(&defaults_envelope_dir()).unwrap();

    // Verify the walkout boundary name resolves through the lookup. Five
    // distinct constructions share the name and the test supplies no R hint,
    // so the last CSV row is the relaxed-policy selection.
    let result = lut
        .lookup_with_policy(
            "Foundation Wall (Walkout)",
            None,
            None,
            None,
            None,
            LutFilterPolicy::RelaxAndWarn,
        )
        .expect("Foundation Wall (Walkout) should have at least one assembly");
    assert!(matches!(
        result.provenance.selection,
        RowSelection::AmbiguousLastRow { .. }
    ));

    assert!(!result.layers.is_empty(), "should have material layers");

    // Total capacitance across all layers (thermal mass).
    let total_capacitance: f64 = result.layers.iter().map(|l| l.capacitance_kj_m2_k).sum();
    assert!(
        total_capacitance > 200.0,
        "walkout foundation wall assembly thermal mass ({:.1} kJ/m²·K) should exceed 200 kJ/m²·K for concrete construction",
        total_capacitance
    );

    // Assembly R-value should be positive (not a zero-thickness placeholder).
    assert!(result.provenance.row.assembly_r_value_m2_k_w > 0.0);

    // Spot-check that construction is concrete-based, not wood-framed.
    assert!(
        !result
            .provenance
            .row
            .boundary_type
            .to_lowercase()
            .contains("woodstud"),
        "walkout foundation wall matched a wood-framed assembly: {}",
        result.provenance.row.boundary_type
    );
}

#[test]
fn csv_boundaries_no_wildcard_fallthrough_for_defined_entries() {
    // Iterate every non-adjacent, non-furniture row in Envelope Boundaries.csv
    // and verify that resolve_boundary_name() returns the expected boundary name.
    // Any mismatch means the CSV and hardcoded mapping have diverged, which would
    // cause the wildcard fallback to be hit for a defined entry.
    use hares_input::envelope_lut::resolve_boundary_name;
    use std::collections::HashSet;

    let boundaries_path = defaults_envelope_dir().join("Envelope Boundaries.csv");
    let mut rdr = csv::Reader::from_path(&boundaries_path).expect("open Envelope Boundaries.csv");

    // Re-import zone_label_to_type and boundary_type_from_boundary_name from the
    // crate-internal helpers. Since they are not pub, we inline minimal copies
    // for the test.
    fn zone_label_to_type(label: &str) -> Option<ZoneType> {
        match label {
            "LIV" => Some(ZoneType::Conditioned),
            "EXT" => Some(ZoneType::Outdoor),
            "GND" => Some(ZoneType::Ground),
            "FND" => Some(ZoneType::Foundation),
            "ATC" => Some(ZoneType::Attic),
            "GAR" => Some(ZoneType::Garage),
            _ => None,
        }
    }
    fn boundary_type_from_name(name: &str) -> Option<BoundaryType> {
        match name {
            "Exterior Wall"
            | "Interior Wall"
            | "Attic Wall"
            | "Garage Wall"
            | "Garage Attached Wall"
            | "Adjacent Wall"
            | "Adjacent Attic Wall"
            | "Adjacent Garage Wall"
            | "Foundation Wall (Walkout)" => Some(BoundaryType::Wall),
            "Roof" | "Attic Roof" | "Garage Roof" | "Adjacent Ceiling" => Some(BoundaryType::Roof),
            "Raised Floor"
            | "Attic Floor"
            | "Foundation Ceiling"
            | "Garage Interior Ceiling"
            | "Garage Ceiling"
            | "Adjacent Floor" => Some(BoundaryType::Floor),
            "Floor" | "Foundation Floor" | "Garage Floor" => Some(BoundaryType::Slab),
            "Window" => Some(BoundaryType::Window),
            "Skylight" => Some(BoundaryType::Skylight),
            "Door" | "Garage Door" => Some(BoundaryType::Door),
            "Foundation Wall" | "Adjacent Foundation Wall" => Some(BoundaryType::FoundationWall),
            "Rim Joist" | "Adjacent Rim Joist" => Some(BoundaryType::RimJoist),
            // Furniture and unrecognized names are intentionally excluded from the mapping.
            _ => None,
        }
    }

    // Boundary names that do not participate in the hardcoded mapping because
    // they are same-zone (furniture) or adjacent-only entries.
    let excluded: HashSet<&str> = [
        "Indoor Furniture",
        "Foundation Furniture",
        "Attic Furniture",
        "Garage Furniture",
        "Interior Wall", // same-zone (LIV/LIV)
    ]
    .into_iter()
    .collect();

    // Adjacent entries are covered by the orientation-aware party-key tests above.
    let skip_adjacent = |name: &str| -> bool { name.starts_with("Adjacent") };

    // Skylight and Window return None — they bypass the LUT.
    let skip_none = |name: &str| -> bool { matches!(name, "Window" | "Skylight") };

    let mut checked = 0usize;
    for result in rdr.records() {
        let record = result.expect("read CSV record");
        let boundary_name = record.get(0).unwrap_or("");
        if excluded.contains(boundary_name)
            || skip_adjacent(boundary_name)
            || skip_none(boundary_name)
        {
            continue;
        }
        let ext_label = record.get(2).unwrap_or("");
        let int_label = record.get(3).unwrap_or("");

        let ext = match zone_label_to_type(ext_label) {
            Some(z) => z,
            None => continue,
        };
        let int = match zone_label_to_type(int_label) {
            Some(z) => z,
            None => continue,
        };
        let bt = match boundary_type_from_name(boundary_name) {
            Some(b) => b,
            None => continue,
        };

        let resolved = resolve_boundary_name(&bt, Some(&int), Some(&ext), None);
        assert_eq!(
            resolved,
            Some(boundary_name),
            "CSV row '{}' ({:?} / {:?}): resolve_boundary_name returned {:?}, expected Some(\"{}\")",
            boundary_name,
            bt,
            (int, ext),
            resolved,
            boundary_name
        );
        checked += 1;
    }

    assert!(
        checked > 0,
        "no CSV rows were checked; test may be misconfigured"
    );
}
