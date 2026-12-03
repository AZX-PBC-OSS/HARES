use hares_input::EnvelopeLookup;

const BOUNDARY_TYPES_HEADER: &str =
    "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n";
const MATERIALS_HEADER: &str =
    "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n";
const BOUNDARIES: &str = "Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label\n\
                          Exterior Wall,EW,EXT,LIV\n";

/// A scratch defaults/envelope directory from three CSV bodies.
fn lut_dir(boundary_types: &str, materials: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create scratch defaults dir");
    std::fs::write(
        dir.path().join("Envelope Boundary Types.csv"),
        format!("{BOUNDARY_TYPES_HEADER}{boundary_types}"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Envelope Materials.csv"),
        format!("{MATERIALS_HEADER}{materials}"),
    )
    .unwrap();
    std::fs::write(dir.path().join("Envelope Boundaries.csv"), BOUNDARIES).unwrap();
    dir
}

/// A filter value no row carries must not silently fail open and return an
/// unrelated construction row.
#[test]
fn unmatched_construction_filter_does_not_fail_open() {
    let dir = lut_dir(
        "Exterior Wall,WoodStud,,WoodStud,R-13,2.2900\n\
         Exterior Wall,ConcreteMasonryUnit,,ConcreteMasonryUnit,R-7,1.6000\n",
        "Exterior Wall,WoodStud,2.2900,10.0\n\
         Exterior Wall,ConcreteMasonryUnit,1.6000,40.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    // No row names a steel-stud construction; lookup must not silently return WoodStud.
    let result = lut.lookup("Exterior Wall", Some("SteelStud"), None, None, None);
    assert!(
        result.is_none(),
        "an unmatched construction filter must not silently fall back to an unrelated row; got {:?}",
        result.map(|r| (r.matched_boundary_type, r.matched_r_value))
    );

    // Same with an R hint: must not silently drop the construction filter and pick by R proximity.
    let result = lut.lookup("Exterior Wall", Some("SteelStud"), None, None, Some(1.6000));
    assert!(
        result.is_none(),
        "an unmatched construction filter with an R hint must not silently fall back to an unrelated row; got {:?}",
        result.map(|r| (r.matched_boundary_type, r.matched_r_value))
    );
}

/// An appended row with the same filter values as an earlier row must override
/// it (last matching row wins) rather than being shadowed by `filtered[0]`.
#[test]
fn appended_row_overrides_earlier_row_without_an_r_hint() {
    let dir = lut_dir(
        "Exterior Wall,Standard,,WoodStud,R-13,2.2900\n\
         Exterior Wall,Standard,,WoodStud,R-21,3.7000\n",
        "Exterior Wall,Standard,2.2900,10.0\n",
    );
    let lut = EnvelopeLookup::load(dir.path()).unwrap();

    let result = lut
        .lookup("Exterior Wall", Some("WoodStud"), None, None, None)
        .expect("lookup succeeds");
    assert_eq!(
        result.matched_r_value, 3.7000,
        "an appended row with the same filter tuple must override the earlier R-13 row; got {}",
        result.matched_r_value
    );
}
