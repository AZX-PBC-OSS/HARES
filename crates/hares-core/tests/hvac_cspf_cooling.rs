//! Assembled-Dwelling verification of native ISO 16358-1 `CSPF` cooling.
//!
//! Fixed-speed air-cooled equipment rated in `CSPF` resolves analytically
//! (`EIR = alpha / CSPF`) and carries the ISO cycling coefficient; a
//! variable-speed ductless mini-split bridges through Park et al. (2020)
//! Table B1 with one consolidated warning; and unsupported `CSPF`
//! configurations fail the build before any step runs.

use std::collections::BTreeMap;

use hares_input::InputSource;
use hares_physics::hvac_ratings::{ISO16358_FSD_CD, ISO16358_FSD_CSPF_TO_COP_35_RATIO};
use hares_types::telemetry_keys as tk;

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

use hvac_assembled::{
    build, build_error, build_with_defaults, cooling_telemetry, hpxml_warnings, hpxml_with_hvac,
    hvac, parameter,
};

/// The cooling-only plant a `CSPF`-rated case wraps: `cooling_type` is the
/// HPXML `<CoolingSystemType>`, `compressor` an optional declared token.
fn cspf_cooling(cooling_type: &str, compressor: Option<&str>, cspf: f64, capacity: f64) -> String {
    let compressor = compressor
        .map(|value| format!("<CompressorType>{value}</CompressorType>"))
        .unwrap_or_default();
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems><PrimaryCoolingSystem idref="CoolingSystem1"/></PrimarySystems>
               <CoolingSystem>
                 <SystemIdentifier id="CoolingSystem1"/>
                 <CoolingSystemType>{cooling_type}</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 <CoolingCapacity>{capacity}</CoolingCapacity>
                 {compressor}
                 <AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
               </CoolingSystem>"#
        ),
        50.0,
        60.0,
    ))
}

/// A ground- or water-source heat pump rated only in `CSPF`, whose fixed
/// speed places it outside ISO 16358-1:2013's air-cooled scope.
fn source_heat_pump(hp_type: &str) -> String {
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>
               <HeatPump>
                 <SystemIdentifier id="HeatPump1"/>
                 <HeatPumpType>{hp_type}</HeatPumpType>
                 <HeatPumpFuel>electricity</HeatPumpFuel>
                 <HeatingCapacity>36000.0</HeatingCapacity>
                 <CoolingCapacity>36000.0</CoolingCapacity>
                 <CompressorType>single stage</CompressorType>
                 <AnnualHeatingEfficiency><Units>COP</Units><Value>3.6</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>CSPF</Units><Value>5.0</Value></AnnualCoolingEfficiency>
               </HeatPump>"#
        ),
        50.0,
        60.0,
    ))
}

/// The custom defaults CSV carrying one native `MSHP Cooler` `CSPF` row,
/// replacing the shipped HVAC multispeed table for one case.
fn native_cspf_defaults() -> BTreeMap<String, InputSource> {
    let csv = "\
HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,Received From,SHR 1,SHR 2,Capacity Ratio 3,Air Flow Ratio 3,COP 3,Capacity Ratio 4,Air Flow Ratio 4,COP 4,SHR 3,SHR 4
MSHP Cooler,5.0 CSPF,4,0.48889,0.52941,4.5,0.66667,0.64706,4.3,test,0.86,0.79,0.84444,0.76471,4.1,1.2,1,3.9,0.75,0.70
";
    let mut files = BTreeMap::new();
    files.insert(
        "HVAC Multispeed Parameters.csv".to_string(),
        InputSource::Text(csv.to_string().into()),
    );
    files
}

/// A fixed-speed room air conditioner rated in `CSPF` resolves analytically
/// to the Clause 6.4 EIR, steps, and carries the ISO cycling coefficient
/// (`C_D = 0.25`), observable in its published part-load factor.
#[test]
fn fixed_speed_cspf_room_ac_resolves_analytically_and_cycles_at_iso_cd() {
    let cspf = 5.5;
    let (_dir, mut dwelling) = build(
        &cspf_cooling("room air conditioner", None, cspf, 12000.0),
        30.0,
    );

    let eir = parameter(dwelling.resolved_model(), "Room AC", "rated_eir").value;
    let expected = ISO16358_FSD_CSPF_TO_COP_35_RATIO / cspf;
    assert!(
        (eir - expected).abs() < 1e-12,
        "the analytical EIR must be alpha / CSPF = {expected}, got {eir}"
    );

    let mut observed_cd = None;
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the CSPF room AC steps");
        let plr = cooling_telemetry(&dwelling, tk::PART_LOAD_RATIO);
        let plf = cooling_telemetry(&dwelling, tk::PART_LOAD_FACTOR);
        if let (Some(plr), Some(plf)) = (plr, plf)
            && plr > 0.0
            && plr < 1.0
            && plf < 1.0
        {
            // PLF = 1 - C_D * (1 - PLR) for a fixed-speed unit with no
            // PLF curve.
            observed_cd = Some((1.0 - plf) / (1.0 - plr));
            break;
        }
    }
    let observed_cd =
        observed_cd.expect("the room AC must cycle at part load on at least one step");
    assert!(
        (observed_cd - ISO16358_FSD_CD).abs() < 1e-9,
        "the fixed-speed CSPF room AC must carry ISO C_D {ISO16358_FSD_CD}, observed {observed_cd}"
    );
}

/// A custom defaults CSV carrying a native `MSHP Cooler` `CSPF` row
/// resolves through the real store with no warning, and its top-stage EIR
/// is the native row's own top-stage COP.
#[test]
fn native_cspf_multispeed_row_resolves_without_warning() {
    let hpxml = cspf_cooling("mini-split", None, 5.0, 12000.0);
    let (_dir, mut dwelling) = build_with_defaults(&hpxml, 40.0, native_cspf_defaults());

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert!(
        warnings.is_empty(),
        "a native CSPF row is not a degraded path, got {warnings:?}"
    );
    let eir = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_eir").value;
    assert!(
        (eir - 1.0 / 3.9).abs() < 1e-12,
        "the native CSPF row's top-stage EIR must be 1/3.9, got {eir}"
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the native CSPF mini-split steps");
    }
}

/// A four-speed ductless mini-split rated only in `CSPF` has no native row
/// in the shipped defaults, so it bridges through Park et al. (2020) Table
/// B1 with exactly one consolidated warning naming the citation, and the
/// bridged SEER drives the resolved stage efficiency.
#[test]
fn ductless_variable_speed_cspf_bridges_through_park_with_one_warning() {
    // SEER_SI = 1.039 * 5.0 - 0.088 = 5.107 Wh/Wh, inside the
    // [4.10, 12.31] market envelope; SEER_IP = 5.107 * 3.412141633.
    let (_dir, mut dwelling) = build(&cspf_cooling("mini-split", None, 5.0, 12000.0), 40.0);

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "the Park bridge reports one consolidated cooling-axis warning, got {warnings:?}"
    );
    let message = &warnings[0].message;
    assert!(
        message.contains("Park") && message.contains("CSPF"),
        "the warning must name the Park bridge and the rating: {message}"
    );

    // The bridged SEER (17.43 Btu/Wh) interpolates the `MSHP Cooler`
    // 17.0 and 20.0 SEER rows' top-stage COPs (2.76069 and 4.303436567).
    let seer_ip = (1.039 * 5.0 - 0.088) * 3.412_141_633;
    let fraction = (seer_ip - 17.0) / (20.0 - 17.0);
    let expected_cop = 2.76069 + fraction * (4.303436567 - 2.76069);
    let eir = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_eir").value;
    assert!(
        (eir - 1.0 / expected_cop).abs() < 1e-12,
        "the bridged top-stage EIR must be {}, got {eir}",
        1.0 / expected_cop
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the Park-bridged mini-split steps");
    }
}

/// A fixed-speed ground- or water-source heat pump rated in `CSPF` is
/// outside ISO 16358-1:2013's air-cooled scope and fails the build before
/// any step runs.
#[test]
fn fixed_speed_source_heat_pump_cspf_fails_closed() {
    for (hp_type, expected_source) in [
        ("ground-to-air", "ground-source"),
        ("water-to-air", "water-source"),
    ] {
        let error = build_error(&source_heat_pump(hp_type), 20.0);
        let message = error.to_string();
        assert!(
            message.contains("CSPF")
                && message.contains(expected_source)
                && message.contains("HeatPump1"),
            "the {hp_type} refusal must name CSPF, {expected_source}, and the system ID: {message}"
        );
    }
}

/// A ductless variable-speed `CSPF` rating whose bridged SEER falls outside
/// Park Table 4's market envelope fails the build rather than fabricating a
/// stage table.
#[test]
fn out_of_envelope_ductless_cspf_fails_closed() {
    // SEER_SI = 1.039 * 3.0 - 0.088 = 3.029 Wh/Wh, below the 4.10 floor.
    let error = build_error(&cspf_cooling("mini-split", None, 3.0, 12000.0), 40.0);
    let message = error.to_string();
    assert!(
        message.contains("CSPF")
            && message.contains("envelope")
            && message.contains("CoolingSystem1"),
        "the refusal must name CSPF, the envelope, and the system ID: {message}"
    );
}

/// A declared two-stage mini-split rated in `CSPF` has no native row and no
/// applicable ductless bridge (which covers only the four-speed variable
/// unit), so the build fails closed.
#[test]
fn two_stage_ductless_cspf_without_native_row_fails_closed() {
    let error = build_error(
        &cspf_cooling("mini-split", Some("two stage"), 5.0, 12000.0),
        40.0,
    );
    let message = error.to_string();
    assert!(
        message.contains("CSPF")
            && message.contains("2-speed")
            && message.contains("CoolingSystem1"),
        "the refusal must name CSPF, the unsupported speed count, and the system ID: {message}"
    );
}

/// A fixed-speed ducted central air conditioner rated in `CSPF` resolves
/// analytically to the Clause 6.4 EIR, and the autosized variant reproduces
/// that EIR after capacity injection.
#[test]
fn fixed_speed_ducted_air_conditioner_cspf_resolves_analytically() {
    let cspf = 5.5;
    let rated = hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems><PrimaryCoolingSystem idref="CoolingSystem1"/></PrimarySystems>
               <CoolingSystem>
                 <SystemIdentifier id="CoolingSystem1"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 <CoolingCapacity>24000.0</CoolingCapacity>
                 <CompressorType>single stage</CompressorType>
                 <AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
               </CoolingSystem>"#
        ),
        50.0,
        60.0,
    ));
    let (_rated_dir, rated_dwelling) = build(&rated, 30.0);
    let expected = ISO16358_FSD_CSPF_TO_COP_35_RATIO / cspf;
    let eir = parameter(
        rated_dwelling.resolved_model(),
        "Air Conditioner",
        "rated_eir",
    )
    .value;
    assert!(
        (eir - expected).abs() < 1e-12,
        "the ducted 1-speed CSPF EIR must be {expected}, got {eir}"
    );

    let autosized = hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems><PrimaryCoolingSystem idref="CoolingSystem1"/></PrimarySystems>
               <CoolingSystem>
                 <SystemIdentifier id="CoolingSystem1"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 <CompressorType>single stage</CompressorType>
                 <AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
               </CoolingSystem>"#
        ),
        50.0,
        60.0,
    ));
    let (_autosized_dir, mut autosized_dwelling) = build(&autosized, 30.0);
    let autosized_eir = parameter(
        autosized_dwelling.resolved_model(),
        "Air Conditioner",
        "rated_eir",
    )
    .value;
    let autosized_capacity = parameter(
        autosized_dwelling.resolved_model(),
        "Air Conditioner",
        "rated_capacity_w",
    )
    .value;
    assert!(
        (autosized_eir - expected).abs() < 1e-12,
        "the autosized CSPF EIR must still be {expected}, got {autosized_eir}"
    );
    assert!(
        autosized_capacity > 0.0,
        "autosizing must inject a positive capacity, got {autosized_capacity}"
    );

    let mut cooling_w_sum = 0.0;
    for _ in 0..autosized_dwelling.clock.total_steps() {
        cooling_w_sum += autosized_dwelling
            .step()
            .expect("the autosized fixed-speed CSPF air conditioner steps")
            .hvac_cooling_w;
    }
    assert!(
        cooling_w_sum > 0.0,
        "the autosized fixed-speed CSPF air conditioner must deliver cooling"
    );
}

/// A fixed-speed ductless mini-split cooler rated in `CSPF` resolves
/// analytically and reports its borrowed single-stage curve family once.
#[test]
fn fixed_speed_mini_split_cooler_cspf_resolves_analytically() {
    let cspf = 5.5;
    let (_dir, mut dwelling) = build(
        &cspf_cooling("mini-split", Some("single stage"), cspf, 12000.0),
        30.0,
    );

    let eir = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_eir").value;
    let expected = ISO16358_FSD_CSPF_TO_COP_35_RATIO / cspf;
    assert!(
        (eir - expected).abs() < 1e-12,
        "the 1-speed CSPF mini-split EIR must be {expected}, got {eir}"
    );

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "the single curve-family fallback is reported once, got {warnings:?}"
    );
    assert!(
        warnings[0].message.contains("ASHP Cooler Single_1"),
        "the warning must name the borrowed curve family: {}",
        warnings[0].message
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the 1-speed CSPF mini-split steps");
    }
}
