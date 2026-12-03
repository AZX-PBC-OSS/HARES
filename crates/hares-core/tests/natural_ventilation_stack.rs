use hares_core::Dwelling;
use hares_envelope::OpeningType;

#[test]
fn hpxml_dwelling_has_a_nonzero_cross_ventilation_stack_height() {
    let fixture = std::path::Path::new("../../tests/fixtures/parity/cz4a_ashp_hpwh");
    let dwelling = Dwelling::from_hpxml_with_reports(
        hares_core::HpxmlInputs {
            hpxml_path: &fixture.join("building.xml"),
            schedule_path: &fixture.join("schedule.csv"),
            weather_path: &fixture.join("weather.epw"),
        },
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").unwrap(),
        chrono::Duration::seconds(60),
        chrono::Duration::hours(1),
        None,
        vec![],
        std::path::Path::new("../../python/hares/defaults")
            .canonicalize()
            .unwrap(),
    )
    .expect("the fixture dwelling builds");

    let nv = dwelling
        .thermal_solver()
        .config()
        .natural_ventilation
        .as_ref()
        .expect("operable windows must enable natural ventilation");

    assert_eq!(nv.opening_type, OpeningType::CrossVentilation);
    assert!(
        nv.dh_m > 0.0,
        "cross-ventilation with zone_height_m={} m must carry a stack height, got dh_m={}",
        nv.zone_height_m,
        nv.dh_m
    );
    assert!(
        nv.dh_m <= nv.zone_height_m + 1e-9,
        "dh_m={} must not exceed the building height {} m",
        nv.dh_m,
        nv.zone_height_m
    );
}
