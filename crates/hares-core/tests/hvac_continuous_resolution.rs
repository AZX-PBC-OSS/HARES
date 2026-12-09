//! Assembled-Dwelling verification of continuous multi-speed HVAC
//! resolution.
//!
//! A multi-speed system whose rated efficiency falls between two defaults
//! CSV anchors must assemble through the real HPXML resolver, interpolate
//! its stage efficiencies, and step without a warning; one whose rating
//! falls outside the anchors must extrapolate and report exactly one
//! consolidated warning per axis. Each case reads the built cooler's own
//! resolved stage-0 efficiency and steps the dwelling for a day.

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

use hvac_assembled::{build, hpxml_warnings, hpxml_with_hvac, hvac, parameter};

/// The 2-speed `Air Conditioner` CSV anchors bracket the in-range rating.
const INTERPOLATED_SEER: f64 = 17.5;
/// The 2-speed `Air Conditioner` CSV family's lowest anchor is 16.0 SEER,
/// so 15.5 is below range and extrapolates.
const EXTRAPOLATED_SEER: f64 = 15.5;

fn two_stage_air_conditioner(seer: f64) -> String {
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatingSystem1"/>
                 <PrimaryCoolingSystem idref="CoolingSystem1"/>
               </PrimarySystems>
               <HeatingSystem>
                 <SystemIdentifier id="HeatingSystem1"/>
                 <HeatingSystemType><Furnace/></HeatingSystemType>
                 <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                 <HeatingCapacity>36000.0</HeatingCapacity>
                 <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
               </HeatingSystem>
               <CoolingSystem>
                 <SystemIdentifier id="CoolingSystem1"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 <CoolingCapacity>24000.0</CoolingCapacity>
                 <CompressorType>two stage</CompressorType>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>{seer}</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
               </CoolingSystem>"#
        ),
        50.0,
        65.0,
    ))
}

fn two_stage_heat_pump(seer: f64, hspf: f64) -> String {
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>
               <HeatPump>
                 <SystemIdentifier id="HeatPump1"/>
                 <HeatPumpType>air-to-air</HeatPumpType>
                 <HeatPumpFuel>electricity</HeatPumpFuel>
                 <HeatingCapacity>36000.0</HeatingCapacity>
                 <CoolingCapacity>36000.0</CoolingCapacity>
                 <CompressorType>two stage</CompressorType>
                 <AnnualHeatingEfficiency><Units>HSPF</Units><Value>{hspf}</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>{seer}</Value></AnnualCoolingEfficiency>
                 <BackupType>integrated</BackupType>
                 <BackupSystemFuel>electricity</BackupSystemFuel>
                 <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
                 <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
               </HeatPump>"#
        ),
        50.0,
        65.0,
    ))
}

/// A 2-speed central air conditioner rated between the 17.0 and 18.0 SEER
/// anchors assembles through the Dwelling, its first-stage EIR is the
/// interpolation of the bracketing rows' COPs, the build emits no warning,
/// and the run delivers cooling.
#[test]
fn in_range_interpolation_reaches_the_built_cooler() {
    let (_dir, mut dwelling) = build(&two_stage_air_conditioner(INTERPOLATED_SEER), 35.0);

    let eir = parameter(dwelling.resolved_model(), "Air Conditioner", "rated_eir").value;
    // The 17.0 and 18.0 SEER rows' first-stage COPs are 4.64342 and
    // 4.95399; the midpoint is 4.798705.
    let expected_cop = (4.64342 + 4.95399) / 2.0;
    assert!(
        (eir - 1.0 / expected_cop).abs() < 1e-12,
        "the interpolated first-stage EIR must be {}, got {eir}",
        1.0 / expected_cop
    );

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("Air Conditioner"))
        .collect();
    assert!(
        warnings.is_empty(),
        "an in-range declared interpolation must resolve silently, got {warnings:?}"
    );

    let mut cooling_w_sum = 0.0;
    for _ in 0..dwelling.clock.total_steps() {
        cooling_w_sum += dwelling
            .step()
            .expect("the interpolated run steps")
            .hvac_cooling_w;
    }
    assert!(
        cooling_w_sum > 0.0,
        "the interpolated 2-speed cooler must deliver cooling in the hot window"
    );
}

/// A 2-speed central air conditioner rated below the lowest anchor (16.0
/// SEER) assembles through the Dwelling, its first-stage EIR is the
/// proportional extrapolation of the boundary row's COP, the build reports
/// exactly one consolidated extrapolation warning, and the run steps.
#[test]
fn out_of_range_extrapolation_reaches_the_built_cooler() {
    let (_dir, mut dwelling) = build(&two_stage_air_conditioner(EXTRAPOLATED_SEER), 35.0);

    let eir = parameter(dwelling.resolved_model(), "Air Conditioner", "rated_eir").value;
    // The 16.0 SEER boundary row's first-stage COP is 4.33748, scaled by
    // the rating ratio 15.5 / 16.0.
    let expected_cop = 4.33748 * EXTRAPOLATED_SEER / 16.0;
    assert!(
        (eir - 1.0 / expected_cop).abs() < 1e-12,
        "the extrapolated first-stage EIR must be {}, got {eir}",
        1.0 / expected_cop
    );

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("Air Conditioner"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "one consolidated cooling-axis warning, got {warnings:?}"
    );
    assert!(
        warnings[0].message.contains("Air Conditioner")
            && warnings[0].message.contains("extrapolated")
            && warnings[0].message.contains("SEER 16"),
        "the warning must name the cooler, the extrapolation, and the boundary anchor: {}",
        warnings[0].message
    );

    let mut cooling_w_sum = 0.0;
    for _ in 0..dwelling.clock.total_steps() {
        cooling_w_sum += dwelling
            .step()
            .expect("the extrapolated run steps")
            .hvac_cooling_w;
    }
    assert!(
        cooling_w_sum > 0.0,
        "the extrapolated 2-speed cooler must deliver cooling in the hot window"
    );
}

/// A 2-speed heat pump rated below both axes' anchor ranges extrapolates
/// both the heating and cooling stage tables and reports exactly one
/// consolidated warning per axis, each naming its own equipment and metric.
#[test]
fn each_heat_pump_axis_reports_one_extrapolation_warning() {
    // The 2-speed `ASHP Heater` family's lowest anchor is 8.7 HSPF and the
    // `ASHP Cooler` family's lowest is 16.0 SEER.
    let (_dir, mut dwelling) = build(&two_stage_heat_pump(15.5, 8.5), 20.0);

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("ASHP"))
        .collect();
    assert_eq!(
        warnings.len(),
        2,
        "one consolidated warning per extrapolating axis, got {warnings:?}"
    );
    let heating = warnings
        .iter()
        .find(|warning| warning.message.contains("ASHP Heater"))
        .unwrap_or_else(|| panic!("a heating-axis warning must be present: {warnings:?}"));
    let cooling = warnings
        .iter()
        .find(|warning| warning.message.contains("ASHP Cooler"))
        .unwrap_or_else(|| panic!("a cooling-axis warning must be present: {warnings:?}"));
    assert!(
        heating.message.contains("heating axis")
            && heating.message.contains("extrapolated")
            && heating.message.contains("HSPF 8.7"),
        "the heating warning must name its axis and anchor: {}",
        heating.message
    );
    assert!(
        cooling.message.contains("cooling axis")
            && cooling.message.contains("extrapolated")
            && cooling.message.contains("SEER 16"),
        "the cooling warning must name its axis and anchor: {}",
        cooling.message
    );

    let heater_eir = parameter(dwelling.resolved_model(), "ASHP Heater", "rated_eir").value;
    let expected_heater_cop = 4.12879 * 8.5 / 8.7;
    assert!(
        (heater_eir - 1.0 / expected_heater_cop).abs() < 1e-12,
        "the extrapolated heater first-stage EIR must be {}, got {heater_eir}",
        1.0 / expected_heater_cop
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the extrapolated heat pump steps");
    }
}
