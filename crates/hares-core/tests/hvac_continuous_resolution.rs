//! Assembled-Dwelling verification of HPXML HVAC resolution and heat-pump
//! capacity behaviour.
//!
//! The resolution cases: a multi-speed system whose rated efficiency falls
//! between two defaults CSV anchors must assemble through the real HPXML
//! resolver, interpolate its stage efficiencies, and step without a warning;
//! one whose rating falls outside the anchors must extrapolate and report
//! exactly one consolidated warning per axis. Each case reads the built
//! cooler's own resolved top-stage efficiency and steps the dwelling for a day.
//!
//! The heat-pump cases: an air-source heat pump declaring the canonical HPXML
//! `<HeatingCapacityRetention>` pair must re-anchor its heating capacity curve
//! to the 47 F-preserving pivot, and at sub-freezing outdoor air its ideal-mode
//! defrost must derate the compressor, call for electric-resistance backup, and
//! meter the HPXML timed defrost draw. Both read the built dwelling's
//! resolved parameters and the equipment's published telemetry, never an
//! internal config field.

use hares_core::Dwelling;
use hares_types::telemetry_keys as tk;

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

use hvac_assembled::{
    build, build_with_overrides, build_with_overrides_at, hpxml_warnings, hpxml_with_hvac, hvac,
    parameter,
};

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
/// anchors assembles through the Dwelling, its top-stage EIR is the
/// interpolation of the bracketing rows' COPs, the build emits no warning,
/// and the run delivers cooling.
#[test]
fn in_range_interpolation_reaches_the_built_cooler() {
    let (_dir, mut dwelling) = build(&two_stage_air_conditioner(INTERPOLATED_SEER), 35.0);

    let eir = parameter(dwelling.resolved_model(), "Air Conditioner", "rated_eir").value;
    // The 17.0 and 18.0 SEER rows' top-stage COPs are 4.29226 and
    // 4.59165; the midpoint is 4.441955.
    let expected_cop = (4.29226 + 4.59165) / 2.0;
    assert!(
        (eir - 1.0 / expected_cop).abs() < 1e-12,
        "the interpolated top-stage EIR must be {}, got {eir}",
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
/// SEER) assembles through the Dwelling, its top-stage EIR is the
/// proportional extrapolation of the boundary row's COP, the build reports
/// exactly one consolidated extrapolation warning, and the run steps.
#[test]
fn out_of_range_extrapolation_reaches_the_built_cooler() {
    let (_dir, mut dwelling) = build(&two_stage_air_conditioner(EXTRAPOLATED_SEER), 35.0);

    let eir = parameter(dwelling.resolved_model(), "Air Conditioner", "rated_eir").value;
    // The 16.0 SEER boundary row's top-stage COP is 3.99889, scaled by
    // the rating ratio 15.5 / 16.0.
    let expected_cop = 3.99889 * EXTRAPOLATED_SEER / 16.0;
    assert!(
        (eir - 1.0 / expected_cop).abs() < 1e-12,
        "the extrapolated top-stage EIR must be {}, got {eir}",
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
    let expected_heater_cop = 3.5847 * 8.5 / 8.7;
    assert!(
        (heater_eir - 1.0 / expected_heater_cop).abs() < 1e-12,
        "the extrapolated heater top-stage EIR must be {}, got {heater_eir}",
        1.0 / expected_heater_cop
    );

    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the extrapolated heat pump steps");
    }
}

// ---------------------------------------------------------------------------
// Assembled air-source heat-pump capacity retention and ideal-mode defrost.
// ---------------------------------------------------------------------------

/// The 47 F AHRI 210/240 rated outdoor dry-bulb, in Celsius.
const RATED_OUTDOOR_TEMP_C: f64 = 8.333_333_333_333_334;
/// The 17 F AHRI 210/240 H3 low-ambient outdoor dry-bulb, in Celsius.
const H3_OUTDOOR_TEMP_C: f64 = -8.333_333_333_333_334;

/// A heating setpoint high enough that the small unit under test stays
/// saturated, so its published compressor capacity is the curve value rather
/// than the solved load.
const SATURATING_HEATING_SETPOINT_F: f64 = 96.0;
const SATURATING_COOLING_SETPOINT_F: f64 = 102.0;

/// A single-speed air-to-air heat pump with electric-resistance backup and an
/// optional canonical HPXML `<HeatingCapacityRetention>` extension.
fn retention_ashp_hpxml(
    capacity_btu_h: f64,
    backup_btu_h: f64,
    retention: Option<(f64, f64)>,
) -> String {
    let retention = retention
        .map(|(fraction, temp_c)| {
            format!(
                "<extension><HeatingCapacityRetention>\
                   <Fraction>{fraction}</Fraction>\
                   <Temperature units=\"C\">{temp_c}</Temperature>\
                 </HeatingCapacityRetention></extension>"
            )
        })
        .unwrap_or_default();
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
                 <HeatingCapacity>{capacity_btu_h}</HeatingCapacity>
                 <CoolingCapacity>{capacity_btu_h}</CoolingCapacity>
                 <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.0</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
                 <BackupType>integrated</BackupType>
                 <BackupSystemFuel>electricity</BackupSystemFuel>
                 <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
                 <BackupHeatingCapacity>{backup_btu_h}</BackupHeatingCapacity>
                 {retention}
               </HeatPump>"#
        ),
        SATURATING_HEATING_SETPOINT_F,
        SATURATING_COOLING_SETPOINT_F,
    ))
}

/// The ASHP's published telemetry value for `key`.
fn ashp_telemetry(dwelling: &Dwelling, key: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .and_then(|eq| eq.telemetry().get(key))
        .unwrap_or_else(|| panic!("the ASHP Heater publishes '{key}'"))
}

/// The ASHP's resolved rated heating capacity, in watts.
fn ashp_rated_capacity_w(dwelling: &Dwelling) -> f64 {
    parameter(dwelling.resolved_model(), "ASHP Heater", "rated_capacity_w").value
}

/// The peak compressor heating capacity over the whole run: the saturated
/// curve value once the startup ramp and the solved load no longer bind.
fn peak_compressor_w(dwelling: &mut Dwelling) -> f64 {
    let mut peak = 0.0_f64;
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the assembled dwelling steps");
        peak = peak.max(ashp_telemetry(dwelling, tk::HP_CAPACITY_W));
    }
    peak
}

/// The defrost state one assembled step published.
#[derive(Clone, Copy, Debug)]
struct DefrostStep {
    hp_capacity_w: f64,
    er_capacity_w: f64,
    part_load_ratio: f64,
    runtime_fraction: f64,
    defrost_active: bool,
    time_fraction: f64,
    capacity_multiplier: f64,
    q_w: f64,
    extra_power_w: f64,
}

fn current_defrost_step(dwelling: &Dwelling) -> DefrostStep {
    DefrostStep {
        hp_capacity_w: ashp_telemetry(dwelling, tk::HP_CAPACITY_W),
        er_capacity_w: ashp_telemetry(dwelling, tk::ER_CAPACITY_W),
        part_load_ratio: ashp_telemetry(dwelling, tk::PART_LOAD_RATIO),
        runtime_fraction: ashp_telemetry(dwelling, tk::RUNTIME_FRACTION),
        defrost_active: ashp_telemetry(dwelling, tk::DEFROST_ACTIVE) == 1.0,
        time_fraction: ashp_telemetry(dwelling, tk::DEFROST_TIME_FRACTION),
        capacity_multiplier: ashp_telemetry(dwelling, tk::DEFROST_CAPACITY_MULTIPLIER),
        q_w: ashp_telemetry(dwelling, tk::DEFROST_Q_W),
        extra_power_w: ashp_telemetry(dwelling, tk::DEFROST_EXTRA_POWER_W),
    }
}

/// Runs the dwelling to completion, recording each step's ASHP defrost state.
fn defrost_steps(dwelling: &mut Dwelling) -> Vec<DefrostStep> {
    let mut steps = Vec::new();
    for _ in 0..dwelling.clock.total_steps() {
        dwelling.step().expect("the assembled dwelling steps");
        steps.push(current_defrost_step(dwelling));
    }
    steps
}

/// The canonical HPXML `<HeatingCapacityRetention>` pair pivots the assembled
/// heating-capacity curve: the saturated 17 F capacity is the declared
/// fraction of the 47 F rated capacity, and the 47 F point itself is preserved
/// (the legacy uniform coefficient scaling drifted it).
#[test]
fn hpxml_retention_pivots_the_assembled_capacity_curve() {
    // A small unit keeps the high-setpoint zone saturated so the published
    // compressor capacity is the curve value, not the solved load.
    const CAPACITY_BTU_H: f64 = 3_000.0;
    const FRACTION: f64 = 0.6;
    let hpxml = retention_ashp_hpxml(
        CAPACITY_BTU_H,
        20_000.0,
        Some((FRACTION, H3_OUTDOOR_TEMP_C)),
    );

    // Defrost is disabled so the capacity the compressor publishes is the
    // re-anchored curve value with no frost derate on top.
    let disable_defrost = serde_json::json!({"ASHP Heater": {"defrost_control": "Disabled"}});

    let (_rated_dir, mut rated) =
        build_with_overrides(&hpxml, RATED_OUTDOOR_TEMP_C, disable_defrost.clone());
    let (_retained_dir, mut retained) =
        build_with_overrides(&hpxml, H3_OUTDOOR_TEMP_C, disable_defrost);

    let rated_w = peak_compressor_w(&mut rated);
    let retained_w = peak_compressor_w(&mut retained);
    let nominal_w = ashp_rated_capacity_w(&rated);

    assert!(
        nominal_w > 0.0,
        "the assembled ASHP must resolve a positive rated capacity"
    );
    assert!(
        (rated_w - nominal_w).abs() <= 1e-6 * nominal_w,
        "the assembled 47 F curve point must preserve the rated capacity exactly: \
         got {rated_w} W, expected {nominal_w} W"
    );
    assert!(
        (retained_w - FRACTION * nominal_w).abs() <= 1e-6 * nominal_w,
        "the assembled 17 F curve point must hit {FRACTION} of the rated \
         capacity: got {retained_w} W, expected {} W",
        FRACTION * nominal_w
    );
}

/// A single-speed air-to-air heat pump whose HPXML omits `<HeatingCapacity>`
/// (so `Dwelling::from_config` autosizes it) with electric-resistance backup.
fn autosized_ashp_hpxml() -> String {
    hpxml_with_hvac(&hvac(
        r#"<PrimarySystems>
             <PrimaryHeatingSystem idref="HeatPump1"/>
             <PrimaryCoolingSystem idref="HeatPump1"/>
           </PrimarySystems>
           <HeatPump>
             <SystemIdentifier id="HeatPump1"/>
             <HeatPumpType>air-to-air</HeatPumpType>
             <HeatPumpFuel>electricity</HeatPumpFuel>
             <CoolingCapacity>12000.0</CoolingCapacity>
             <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.0</Value></AnnualHeatingEfficiency>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
             <BackupType>integrated</BackupType>
             <BackupSystemFuel>electricity</BackupSystemFuel>
             <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
             <BackupHeatingCapacity>12000.0</BackupHeatingCapacity>
           </HeatPump>"#,
        SATURATING_HEATING_SETPOINT_F,
        SATURATING_COOLING_SETPOINT_F,
    ))
}

fn assert_defrost_steps_bit_identical(expected: &DefrostStep, actual: &DefrostStep, step: usize) {
    let fields: [(&str, f64, f64); 8] = [
        (
            "hp_capacity_w",
            expected.hp_capacity_w,
            actual.hp_capacity_w,
        ),
        (
            "er_capacity_w",
            expected.er_capacity_w,
            actual.er_capacity_w,
        ),
        (
            "part_load_ratio",
            expected.part_load_ratio,
            actual.part_load_ratio,
        ),
        (
            "runtime_fraction",
            expected.runtime_fraction,
            actual.runtime_fraction,
        ),
        (
            "time_fraction",
            expected.time_fraction,
            actual.time_fraction,
        ),
        (
            "capacity_multiplier",
            expected.capacity_multiplier,
            actual.capacity_multiplier,
        ),
        ("q_w", expected.q_w, actual.q_w),
        (
            "extra_power_w",
            expected.extra_power_w,
            actual.extra_power_w,
        ),
    ];
    for (name, expected, actual) in fields {
        assert_eq!(
            expected.to_bits(),
            actual.to_bits(),
            "step {step}: restored {name} differs: {actual} vs {expected}"
        );
    }
    assert_eq!(
        expected.defrost_active, actual.defrost_active,
        "step {step}: restored defrost_active differs"
    );
}

/// An HPXML air-source heat pump with no declared heating capacity assembles
/// through the real HPXML -> autosize -> `Dwelling` path: the resolved policy
/// is timed reverse-cycle defrost at the 0.058333 IDD fraction, the
/// reverse-cycle EIR falls back to the 0.1528 `Defrosteir` scalar, and a
/// checkpoint taken mid-run resumes bit-identically.
#[test]
fn autosized_hpxml_ashp_resolves_timed_reverse_cycle_defrost_and_resumes_from_checkpoint() {
    const OAT_C: f64 = -10.0;
    const CHECKPOINT_STEP: usize = 8;
    let hpxml = autosized_ashp_hpxml();

    let (_dir, mut continuous) = build(&hpxml, OAT_C);
    let rated_w = ashp_rated_capacity_w(&continuous);
    assert!(
        rated_w > 0.0,
        "omitting <HeatingCapacity> must autosize a positive rated capacity"
    );
    let total_steps =
        usize::try_from(continuous.clock.total_steps()).expect("the run horizon fits in memory");

    let mut steps = Vec::with_capacity(total_steps);
    for _ in 0..CHECKPOINT_STEP {
        continuous.step().expect("the autosized dwelling steps");
        steps.push(current_defrost_step(&continuous));
    }
    let checkpoint = continuous
        .save_checkpoint()
        .expect("the autosized mid-run checkpoint saves");

    let (_resume_dir, mut resumed) = build(&hpxml, OAT_C);
    resumed
        .load_checkpoint(checkpoint)
        .expect("the autosized checkpoint restores into a fresh dwelling");
    assert_eq!(
        resumed.clock.total_steps(),
        total_steps as u64,
        "the restored dwelling keeps the run horizon"
    );

    for step in CHECKPOINT_STEP..total_steps {
        continuous
            .step()
            .expect("the continuous autosized run steps");
        let expected = current_defrost_step(&continuous);
        resumed.step().expect("the restored autosized run steps");
        let actual = current_defrost_step(&resumed);
        assert_defrost_steps_bit_identical(&expected, &actual, step);
        steps.push(expected);
    }

    let defrost_step = steps
        .iter()
        .find(|step| step.defrost_active && step.hp_capacity_w > 0.0 && step.part_load_ratio >= 1.0)
        .copied()
        .unwrap_or_else(|| {
            panic!(
                "the sub-freezing autosized run must reach a saturated defrost step; \
                 defrost-active steps: {}",
                steps.iter().filter(|step| step.defrost_active).count()
            )
        });

    assert!(
        (defrost_step.time_fraction - 0.058_333).abs() <= 1e-12,
        "the HPXML air-source heat pump must resolve the timed 0.058333 defrost fraction, \
         got {}",
        defrost_step.time_fraction
    );
    assert!(
        defrost_step.capacity_multiplier > 0.0 && defrost_step.capacity_multiplier < 1.0,
        "the timed defrost derate must bound capacity below the clear-sky value, got {}",
        defrost_step.capacity_multiplier
    );
    assert!(
        defrost_step.q_w > 0.0,
        "reverse-cycle defrost must carry its positive melt term, got {}",
        defrost_step.q_w
    );
    let expected_extra_w =
        0.1528 * (rated_w / 1.01667) * defrost_step.time_fraction * defrost_step.runtime_fraction;
    assert!(
        (defrost_step.extra_power_w - expected_extra_w).abs()
            <= 1e-6 * expected_extra_w.abs().max(1.0),
        "the reverse-cycle defrost draw must use the 0.1528 Defrosteir scalar: \
         got {} W, expected {} W",
        defrost_step.extra_power_w,
        expected_extra_w
    );
}

/// Explicit defrost parameters override the HPXML timed policy and survive
/// autosizing through the real dwelling assembly path. A constant EIR curve
/// keeps the expected draw independent of the inlet wet-bulb, while disabling
/// the discrete cycle makes the configured fraction and average draw visible
/// on every saturated frost step at a fine timestep.
#[test]
fn autosized_hpxml_ashp_preserves_explicit_defrost_overrides() {
    const TIME_FRACTION: f64 = 0.166_667;
    const DEFROST_EIR: f64 = 0.25;
    let overrides = serde_json::json!({
        "ASHP Heater": {
            "defrost_time_fraction": TIME_FRACTION,
            "defrost_eir_coeffs": [DEFROST_EIR, 0.0, 0.0, 0.0, 0.0, 0.0],
            "defrost_discrete_cycle": false
        }
    });
    let (_dir, mut dwelling) = build_with_overrides_at(
        &autosized_ashp_hpxml(),
        -10.0,
        overrides,
        chrono::Duration::seconds(60),
    );
    let rated_w = ashp_rated_capacity_w(&dwelling);
    assert!(rated_w > 0.0, "the heat pump must autosize");

    let steps = defrost_steps(&mut dwelling);
    let step = steps
        .iter()
        .find(|step| step.defrost_active && step.hp_capacity_w > 0.0 && step.part_load_ratio >= 1.0)
        .copied()
        .expect("the fine-step run must reach a saturated frost step");

    assert!(
        (step.time_fraction - TIME_FRACTION).abs() <= 1e-12,
        "the explicit high-duty fraction must win over the HPXML default, got {}",
        step.time_fraction
    );
    assert!(step.q_w > 0.0, "reverse-cycle defrost must remain active");
    let expected_extra_w =
        DEFROST_EIR * (rated_w / 1.01667) * TIME_FRACTION * step.runtime_fraction;
    assert!(
        expected_extra_w > 0.0
            && (step.extra_power_w - expected_extra_w).abs()
                <= 1e-6 * expected_extra_w.abs().max(1.0),
        "the explicit curve and continuous toggle must determine the draw: got {} W, expected {} W",
        step.extra_power_w,
        expected_extra_w
    );
}

/// At sub-freezing outdoor air the assembled ASHP runs ideal-mode defrost:
/// the frost derate bounds the compressor capacity below the pivoted cold
/// capacity, the electric-resistance backup fills the residual, and the
/// HPXML timed reverse-cycle defrost draw follows EnergyPlus's
/// `0.1528 * (rated / 1.01667) * time_fraction * runtime_fraction`.
#[test]
fn ashp_ideal_defrost_derates_capacity_and_fires_backup_with_energyplus_power() {
    const CAPACITY_BTU_H: f64 = 6_000.0;
    const FRACTION: f64 = 0.6;
    const OAT_C: f64 = -10.0;
    let hpxml = retention_ashp_hpxml(
        CAPACITY_BTU_H,
        12_000.0,
        Some((FRACTION, H3_OUTDOOR_TEMP_C)),
    );

    let (_dir, mut dwelling) = build(&hpxml, OAT_C);
    let rated_w = ashp_rated_capacity_w(&dwelling);
    assert!(
        rated_w > 0.0,
        "the assembled ASHP must resolve a positive rated capacity"
    );

    // The companion run disables defrost so its saturated capacity is the
    // pivoted cold capacity the frost derate must bound.
    let disable_defrost = serde_json::json!({"ASHP Heater": {"defrost_control": "Disabled"}});
    let (_clear_dir, mut clear) = build_with_overrides(&hpxml, OAT_C, disable_defrost);
    let cold_capacity_w = peak_compressor_w(&mut clear);

    let steps = defrost_steps(&mut dwelling);

    // A saturated defrost step: the compressor is at full duty and its
    // published capacity is the post-defrost ceiling, not the solved load.
    let saturated_defrost = steps
        .iter()
        .find(|step| step.defrost_active && step.hp_capacity_w > 0.0 && step.part_load_ratio >= 1.0)
        .copied()
        .unwrap_or_else(|| {
            panic!(
                "the sub-freezing run must reach a saturated defrost step; \
                 defrost-active steps: {}",
                steps.iter().filter(|s| s.defrost_active).count()
            )
        });

    assert!(
        saturated_defrost.capacity_multiplier < 1.0,
        "the timed frost derate must reduce capacity below the clear-sky value, \
         got multiplier {}",
        saturated_defrost.capacity_multiplier
    );
    let expected_derated_w =
        cold_capacity_w * saturated_defrost.capacity_multiplier - saturated_defrost.q_w;
    assert!(
        (saturated_defrost.hp_capacity_w - expected_derated_w).abs()
            <= 1e-6 * expected_derated_w.abs().max(1.0),
        "the post-defrost compressor capacity must be the pivoted cold capacity \
         times the frost multiplier minus the melt term: got {} W, expected {} W \
         ({} W * {} - {} W)",
        saturated_defrost.hp_capacity_w,
        expected_derated_w,
        cold_capacity_w,
        saturated_defrost.capacity_multiplier,
        saturated_defrost.q_w,
    );

    let expected_extra_w = 0.1528
        * (rated_w / 1.01667)
        * saturated_defrost.time_fraction
        * saturated_defrost.runtime_fraction;
    assert!(
        (saturated_defrost.extra_power_w - expected_extra_w).abs()
            <= 1e-6 * expected_extra_w.abs().max(1.0),
        "the timed defrost draw must follow EnergyPlus: got {} W, expected {} W",
        saturated_defrost.extra_power_w,
        expected_extra_w
    );

    let backup_step = steps
        .iter()
        .find(|step| step.defrost_active && step.er_capacity_w > 0.0)
        .copied()
        .unwrap_or_else(|| {
            panic!(
                "the frost derate must drop the compressor below the request and \
                 call for backup at a defrost step; ER readings: {:?}",
                steps
                    .iter()
                    .filter(|s| s.defrost_active)
                    .map(|s| s.er_capacity_w)
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        backup_step.hp_capacity_w < cold_capacity_w,
        "the backup must fire on a frost-shortened compressor below the clear-sky \
         cold capacity: {} W vs {} W",
        backup_step.hp_capacity_w,
        cold_capacity_w
    );
}
