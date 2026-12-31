//! Assembled-Dwelling verification of declared 1-speed and 2-speed
//! mini-splits, and of the four-speed variable-speed default.
//!
//! Each case drives the real HPXML resolver through `Dwelling::from_config`
//! and reads the built cooler's own resolved top-stage capacity and
//! efficiency plus its published speed index. A declared single-stage
//! mini-split stays analytical, a declared two-stage mini-split
//! downsamples the four stored stages to two and never runs a third stage,
//! and the omitted-`<CompressorType>` default reaches the four-stage
//! ladder's top.

use hares_types::{EndUse, telemetry_keys as tk};

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

use hvac_assembled::{
    build, build_at, build_with_overrides_at, cooling_telemetry, hpxml_warnings, hpxml_with_hvac,
    hvac, hvac_telemetry, parameter, two_stage_air_source_heat_pump,
};

/// A 12,000 Btu/h cooling-only mini-split with an optional declared
/// `<CompressorType>` and an explicit capacity.
fn cooling_only_mini_split(compressor: Option<&str>, capacity_btu_h: Option<f64>) -> String {
    let compressor = compressor
        .map(|value| format!("<CompressorType>{value}</CompressorType>"))
        .unwrap_or_default();
    let capacity = capacity_btu_h
        .map(|value| format!("<CoolingCapacity>{value}</CoolingCapacity>"))
        .unwrap_or_default();
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems><PrimaryCoolingSystem idref="CoolingSystem1"/></PrimarySystems>
               <CoolingSystem>
                 <SystemIdentifier id="CoolingSystem1"/>
                 <CoolingSystemType>mini-split</CoolingSystemType>
                 <CoolingSystemFuel>electricity</CoolingSystemFuel>
                 {capacity}
                 {compressor}
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
               </CoolingSystem>"#
        ),
        50.0,
        60.0,
    ))
}

/// A mini-split heat pump with the same declared compressor mode on both axes.
fn mini_split_heat_pump(compressor: &str) -> String {
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>
               <HeatPump>
                 <SystemIdentifier id="HeatPump1"/>
                 <HeatPumpType>mini-split</HeatPumpType>
                 <HeatPumpFuel>electricity</HeatPumpFuel>
                 <HeatingCapacity>12000.0</HeatingCapacity>
                 <CoolingCapacity>12000.0</CoolingCapacity>
                 <CompressorType>{compressor}</CompressorType>
                 <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               </HeatPump>"#
        ),
        50.0,
        60.0,
    ))
}

/// The peak speed index the cooler reports over a hot day.
fn peak_cooling_speed(dwelling: &mut hares_core::Dwelling) -> f64 {
    let mut peak = 0.0_f64;
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the run steps");
        peak = peak.max(cooling_telemetry(dwelling, tk::SPEED_INDEX).unwrap_or(0.0));
    }
    peak
}

/// A declared single-stage mini-split resolves analytically: its first-stage
/// EIR is the Btu/Wh-to-EIR conversion of the SEER rating (no CSV stage
/// lookup), its one curve-family fallback is reported once, and the built
/// cooler never leaves stage zero.
#[test]
fn single_stage_mini_split_steps_analytically_at_one_speed() {
    let (_dir, mut dwelling) = build(
        &cooling_only_mini_split(Some("single stage"), Some(12000.0)),
        40.0,
    );

    let eir = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_eir").value;
    let expected = hares_physics::constants::BTU_PER_HR_PER_W / 16.0;
    assert!(
        (eir - expected).abs() < 1e-12,
        "a 1-speed mini-split must resolve analytically to {expected}, got {eir}"
    );
    let capacity = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_capacity_w").value;
    assert!(
        (capacity - 12000.0 * 0.293_071_07).abs() < 1e-6,
        "a 1-speed mini-split keeps its full rated capacity, got {capacity}"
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

    assert_eq!(
        peak_cooling_speed(&mut dwelling),
        0.0,
        "a single-stage cooler must never leave stage zero"
    );
}

/// A declared single-stage mini-split heat pump keeps both axes at stage
/// zero while delivering heating and cooling through the assembled Dwelling.
#[test]
fn single_stage_mini_split_heat_pump_steps_both_axes_at_one_speed() {
    let hpxml = mini_split_heat_pump("single stage");
    for (outdoor_c, end_use) in [
        (-5.0, hares_types::EndUse::HVAC_HEATING),
        (35.0, hares_types::EndUse::HVAC_COOLING),
    ] {
        let (_dir, mut dwelling) = build(&hpxml, outdoor_c);
        let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
            .into_iter()
            .filter(|warning| warning.message.contains("MSHP"))
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "only the cooler's single-stage curve fallback warns: {warnings:?}"
        );
        assert!(warnings[0].message.contains("ASHP Cooler Single_1"));

        let mut delivered_w_sum = 0.0;
        let mut peak_speed = 0.0_f64;
        for _ in 0..dwelling.clock.total_steps() {
            let result = dwelling.step().expect("the single-stage heat pump steps");
            delivered_w_sum += if end_use == hares_types::EndUse::HVAC_HEATING {
                result.hvac_heating_w
            } else {
                result.hvac_cooling_w
            };
            peak_speed =
                peak_speed.max(hvac_telemetry(&dwelling, &end_use, tk::SPEED_INDEX).unwrap_or(0.0));
        }
        assert!(
            delivered_w_sum > 0.0,
            "the {end_use:?} axis must deliver power at {outdoor_c} C"
        );
        assert_eq!(
            peak_speed, 0.0,
            "the {end_use:?} axis must remain single-speed"
        );
    }
}

/// A declared two-stage mini-split downsamples the four stored `MSHP Cooler`
/// stages to the endpoint pair, keeps the source top-capacity ratio, borrows
/// the ASHP double-stage curves, and never reaches the four-stage ladder's
/// top even under the load that drives the omitted-`<CompressorType>`
/// default to stage three.
#[test]
fn two_stage_mini_split_downsamples_and_never_reaches_the_four_stage_ladder() {
    let (_dir, mut dwelling) = build(
        &cooling_only_mini_split(Some("two stage"), Some(6000.0)),
        40.0,
    );

    let capacity = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_capacity_w").value;
    // The four-speed `MSHP Cooler` 16.0 SEER row's top-stage capacity
    // ratio is 1.2 (the overdrive stage), and the downsample keeps the
    // endpoint pair [0, 3].
    let expected = 6000.0 * 0.293_071_07 * 1.2;
    assert!(
        (capacity - expected).abs() < 1e-6,
        "the downsampled top stage must keep the 1.2 ratio ({expected} W), got {capacity}"
    );
    let eir = parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_eir").value;
    assert!(
        (eir - 1.0 / 2.99).abs() < 1e-12,
        "the downsampled top stage must keep the 16.0 SEER row's stage-4 COP, got {eir}"
    );

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "downsampling and the curve fallback consolidate into one warning, got {warnings:?}"
    );
    let message = &warnings[0].message;
    assert!(
        message.contains("downsampled 4 stored stages to 2")
            && message.contains("[0, 3]")
            && message.contains("ASHP Cooler Double_1..2"),
        "the warning must name the downsample and the borrowed curves: {message}"
    );

    // The same capacity and weather drive the omitted-`<CompressorType>`
    // default to stage three, so a two-stage unit staying at or below stage
    // one is a real bound rather than an unloaded run.
    let (_four_dir, mut four_stage) = build(&cooling_only_mini_split(None, Some(6000.0)), 40.0);
    assert_eq!(
        peak_cooling_speed(&mut four_stage),
        3.0,
        "the four-stage default must reach its top stage under these conditions"
    );
    assert_eq!(
        peak_cooling_speed(&mut dwelling),
        1.0,
        "a two-stage cooler must use its top stage and never reach a third stage"
    );
}

/// A mini-split that omits `<CompressorType>` keeps the four-speed
/// variable-speed model: it uses its own `Variable_1..4` curves with no
/// degraded-path warning, and a hot day drives it to the fourth stage.
#[test]
fn four_speed_mini_split_default_reaches_the_top_stage() {
    let (_dir, mut dwelling) = build(&cooling_only_mini_split(None, Some(6000.0)), 40.0);

    let warnings: Vec<_> = hpxml_warnings(&mut dwelling)
        .into_iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert!(
        warnings.is_empty(),
        "the four-speed default is not a degraded path, got {warnings:?}"
    );
    assert_eq!(
        peak_cooling_speed(&mut dwelling),
        3.0,
        "a hot day must drive the four-speed mini-split to its fourth stage"
    );
}

/// An autosized declared single- or two-stage mini-split rebuilds after
/// capacity injection to the same stage table: its top-stage EIR matches
/// the explicitly sized case and its autosized capacity is positive.
#[test]
fn autosized_mini_split_reproduces_the_rated_stage_efficiency() {
    for compressor in ["single stage", "two stage"] {
        let (_rated_dir, rated) = build(
            &cooling_only_mini_split(Some(compressor), Some(12000.0)),
            40.0,
        );
        let rated_eir = parameter(rated.resolved_model(), "MSHP Cooler", "rated_eir").value;

        let (_autosized_dir, autosized) =
            build(&cooling_only_mini_split(Some(compressor), None), 40.0);
        let autosized_eir = parameter(autosized.resolved_model(), "MSHP Cooler", "rated_eir").value;
        let autosized_capacity = parameter(
            autosized.resolved_model(),
            "MSHP Cooler",
            "rated_capacity_w",
        )
        .value;

        assert!(
            (autosized_eir - rated_eir).abs() < 1e-12,
            "the {compressor} post-autosize rebuild must reproduce the rated \
             top-stage EIR ({rated_eir}), got {autosized_eir}"
        );
        assert!(
            autosized_capacity > 0.0,
            "autosizing the {compressor} mini-split must inject a positive capacity, \
             got {autosized_capacity}"
        );
    }
}

/// A declared two-stage mini-split heat pump resolves both axes to two
/// speeds, downsamples both stage tables, borrows both ASHP double-stage
/// curve families, and steps through a day.
#[test]
fn two_stage_mini_split_heat_pump_resolves_and_steps_both_axes() {
    let hpxml = mini_split_heat_pump("two stage");
    let (_dir, mut dwelling) = build(&hpxml, 20.0);

    let warnings = hpxml_warnings(&mut dwelling);
    let heating: Vec<_> = warnings
        .iter()
        .filter(|warning| warning.message.contains("MSHP Heater"))
        .collect();
    let cooling: Vec<_> = warnings
        .iter()
        .filter(|warning| warning.message.contains("MSHP Cooler"))
        .collect();
    assert_eq!(
        heating.len(),
        1,
        "one heating-axis warning, got {heating:?}"
    );
    assert_eq!(
        cooling.len(),
        1,
        "one cooling-axis warning, got {cooling:?}"
    );
    assert!(
        heating[0].message.contains("ASHP Heater Double_1..2"),
        "the heater borrows the ASHP double-stage curves: {}",
        heating[0].message
    );
    assert!(
        cooling[0].message.contains("ASHP Cooler Double_1..2"),
        "the cooler borrows the ASHP double-stage curves: {}",
        cooling[0].message
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the two-stage heat pump steps");
    }
}

/// A variable-speed mini-split whose heating (COP) and cooling (EER) ratings
/// both miss the defaults table keeps a symmetric four-stage fallback ladder
/// on both axes: stage zero starts at `0.48889 * rated` (cooling) and
/// `0.4 * rated` (heating), the reported rated capacity is the
/// top-stage overdrive (`1.2 * rated`) on both axes, and a heavy cooling
/// load reaches stage three with top-stage overdrive delivery.
#[test]
fn kind_missed_variable_speed_mini_split_keeps_four_stage_cooling_and_heating_ladders() {
    let rated_btu_h = 6000.0;
    let rated_w = rated_btu_h * 0.293_071_07;
    let xml = hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>
               <HeatPump>
                 <SystemIdentifier id="HeatPump1"/>
                 <HeatPumpType>mini-split</HeatPumpType>
                 <HeatPumpFuel>electricity</HeatPumpFuel>
                 <HeatingCapacity>{rated_btu_h}</HeatingCapacity>
                 <CoolingCapacity>{rated_btu_h}</CoolingCapacity>
                 <AnnualHeatingEfficiency><Units>COP</Units><Value>4.0</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>EER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
               </HeatPump>"#
        ),
        50.0,
        60.0,
    ));

    let (_dir, mut dwelling) = build(&xml, 35.0);

    let cooler_top_stage =
        parameter(dwelling.resolved_model(), "MSHP Cooler", "rated_capacity_w").value;
    let expected_cooler_top_stage = rated_w * 1.2;
    assert!(
        (cooler_top_stage - expected_cooler_top_stage).abs() < 1e-6,
        "the kind-missed four-stage cooler's top stage must be 1.2 * rated \
         ({expected_cooler_top_stage} W), got {cooler_top_stage}"
    );

    let heater_top_stage =
        parameter(dwelling.resolved_model(), "MSHP Heater", "rated_capacity_w").value;
    let expected_heater_top_stage = rated_w * 1.2;
    assert!(
        (heater_top_stage - expected_heater_top_stage).abs() < 1e-6,
        "the kind-missed four-stage heater's top stage must be 1.2 * rated \
         ({expected_heater_top_stage} W), got {heater_top_stage}"
    );

    let mut peak_speed = 0.0_f64;
    let mut peak_coil_w = 0.0_f64;
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the kind-missed mini-split steps");
        peak_speed = peak_speed.max(cooling_telemetry(&dwelling, tk::SPEED_INDEX).unwrap_or(0.0));
        let sensible = cooling_telemetry(&dwelling, tk::COIL_SENSIBLE_COOLING_W).unwrap_or(0.0);
        let latent = cooling_telemetry(&dwelling, tk::COIL_LATENT_COOLING_W).unwrap_or(0.0);
        peak_coil_w = peak_coil_w.max(sensible + latent);
    }
    assert_eq!(
        peak_speed, 3.0,
        "the kind-missed variable-speed cooler must reach stage three on its four-stage ladder"
    );
    assert!(
        peak_coil_w > rated_w * 1.05,
        "the four-stage top overdrive stage (1.2 * rated) must deliver above rated capacity \
         ({rated_w} W) at 35 C outdoor, got {peak_coil_w} W"
    );
}

/// A two-stage HPXML heat pump across 60 s, 900 s and 3600 s steps: the ideal
/// path (900 s and 3600 s) brackets the heating load between Stage 0 and the
/// top stage with unity PLR, PLF and RTF and no emergency-resistance backup
/// on mid-bracket steps, while the 60 s fine-cycling path keeps its
/// thermostat staging and reaches the high stage. The 3000 Btu/h nameplate
/// keeps the heating load above the top-stage capacity after the exact-T^4 interior longwave and dynamic
/// ISO 15099 window interior convection lowered it, so the above-top call,
/// mid-bracket solve, and 60 s low-stage cycles all remain reachable.
#[test]
fn two_stage_heat_pump_heating_stages_without_premature_backup_across_resolutions() {
    for time_res in [60_i64, 900, 3600] {
        let (_dir, mut dwelling) = build_with_overrides_at(
            &two_stage_air_source_heat_pump(3000.0),
            5.0,
            serde_json::json!({"ASHP Heater": {"er_lockout_temp_c": 100.0}}),
            chrono::Duration::seconds(time_res),
        );
        let mut high_stage_steps = 0;
        let mut mid_bracket_steps = 0;
        let mut low_stage_cycling_steps = 0;
        let mut backup_steps = 0;
        for _ in 0..dwelling.clock.total_steps() {
            let result = dwelling.step().expect("the two-stage heat pump steps");
            if result.hvac_heating_w <= 1e-6 {
                continue;
            }
            let speed =
                hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::SPEED_INDEX).unwrap_or(-1.0);
            let speed_frac =
                hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::SPEED_FRAC).unwrap_or(-1.0);
            let er_w = hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::ER_CAPACITY_W)
                .expect("the heating equipment must publish its resistance capacity");
            if speed == 1.0 {
                high_stage_steps += 1;
            }
            if er_w > 0.0 {
                backup_steps += 1;
            }
            if speed == 0.0 && speed_frac > 0.0 && speed_frac < 1.0 {
                if time_res < 300 {
                    low_stage_cycling_steps += 1;
                } else {
                    mid_bracket_steps += 1;
                    assert_eq!(
                        er_w, 0.0,
                        "time_res={time_res}: a mid-bracket heating step below top-stage capacity \
                         must not fire emergency resistance"
                    );
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::PART_LOAD_RATIO),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket heating bracket runs full-on"
                    );
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::PART_LOAD_FACTOR),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket heating bracket has no cycling penalty"
                    );
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_HEATING, tk::RUNTIME_FRACTION),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket heating bracket runs continuously"
                    );
                }
            }
        }
        assert!(
            high_stage_steps > 0,
            "time_res={time_res}: the heating run must reach the top stage"
        );
        assert!(
            backup_steps > 0,
            "time_res={time_res}: the above-top load must prove backup is eligible"
        );
        if time_res < 300 {
            assert!(
                low_stage_cycling_steps > 0,
                "time_res={time_res}: the 60 s fine-cycling path must keep its low-stage cycles"
            );
        } else {
            assert!(
                mid_bracket_steps > 0,
                "time_res={time_res}: the ideal heating run must land mid-bracket"
            );
        }
    }
}

/// A two-stage HPXML heat pump across 60 s, 900 s and 3600 s cooling steps:
/// the ideal path brackets the load extensively between Stage 0 and the top
/// stage (speed_frac blends the top stage, with unity PLR, PLF and RTF),
/// while the 60 s fine-cycling path keeps its thermostat staging and reaches
/// the high stage.
#[test]
fn two_stage_heat_pump_cooling_blends_the_top_stage_across_resolutions() {
    for time_res in [60_i64, 900, 3600] {
        let (_dir, mut dwelling) = build_at(
            &two_stage_air_source_heat_pump(6000.0),
            40.0,
            chrono::Duration::seconds(time_res),
        );
        let mut high_stage_steps = 0;
        let mut mid_bracket_steps = 0;
        let mut low_stage_steps = 0;
        for _ in 0..dwelling.clock.total_steps() {
            let result = dwelling.step().expect("the two-stage heat pump steps");
            if result.hvac_cooling_w <= 1e-6 {
                continue;
            }
            let speed =
                hvac_telemetry(&dwelling, &EndUse::HVAC_COOLING, tk::SPEED_INDEX).unwrap_or(-1.0);
            let speed_frac =
                hvac_telemetry(&dwelling, &EndUse::HVAC_COOLING, tk::SPEED_FRAC).unwrap_or(-1.0);
            if speed == 1.0 {
                high_stage_steps += 1;
            }
            if speed == 0.0 && speed_frac > 0.0 && speed_frac < 1.0 {
                if time_res < 300 {
                    low_stage_steps += 1;
                } else {
                    mid_bracket_steps += 1;
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_COOLING, tk::PART_LOAD_RATIO),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket cooling bracket runs full-on"
                    );
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_COOLING, tk::PART_LOAD_FACTOR),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket cooling bracket has no cycling penalty"
                    );
                    assert_eq!(
                        hvac_telemetry(&dwelling, &EndUse::HVAC_COOLING, tk::RUNTIME_FRACTION),
                        Some(1.0),
                        "time_res={time_res}: a mid-bracket cooling bracket runs continuously"
                    );
                }
            }
        }
        assert!(
            high_stage_steps > 0,
            "time_res={time_res}: the cooling run must use the top stage"
        );
        if time_res < 300 {
            assert!(
                low_stage_steps > 0,
                "time_res={time_res}: the 60 s fine-cycling path must keep its low-stage cycles"
            );
        } else {
            assert!(
                mid_bracket_steps > 0,
                "time_res={time_res}: the ideal cooling run must land mid-bracket"
            );
        }
    }
}
