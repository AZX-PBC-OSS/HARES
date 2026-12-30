//! Sub-300 s HVAC control-law behavioural pins on the assembled dwelling.
//!
//! Every real HVAC equipment class runs solver-driven load-to-setpoint
//! control at every timestep: the delivered capacity comes from the thermal
//! solver's ideal-capacity back-solve, and the unit publishes a part-load
//! ratio, part-load factor, and runtime fraction instead of a proportional
//! thermostat band duty. The pins hold that law at the resolutions the fleet
//! runs (1, 60, 120, 240, 300 and 900 s):
//!
//! - a resolution sweep in cooling and heating stays within 5 % of the 900 s
//!   delivered energy, and the old artificial 240 s / 300 s control-law
//!   discontinuity is gone (|E(240) - E(300)| / E(300) < 1.5 %);
//! - cooling energy is invariant across the 0.5 / 1.0 / 2.0 C thermostat
//!   hysteresis settings at 60 s against 900 s, strictly under 5 %;
//! - the 60 s units modulate fractionally and meter consistently (RTF =
//!   PLR / PLF, delivered thermal output matches the zone gain and the
//!   equipment's own fuel/electric flow);
//! - ordinary 60 s dwelling runs report no unexpected
//!   `ideal_capacity_unsolved_steps`;
//! - the 60 s lockouts (min-on, min-off, min-cycle, compressor OAT, ER
//!   temperature, defrost, saturation) and the external control precedence
//!   (`DutyCycle`, `LoadFraction`, `PowerLimit`, `ModeOverride`,
//!   `DemandResponse`, `MaxCapacityFraction`) keep their assembled contracts.
//!
//! `base.xml` carries the gas furnace and central AC sharing the conditioned
//! zone at its TM3 weather; the modulation and starvation pins use its
//! January (heating) and July (cooling) windows.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_types::{ControlSignal, EndUse, OperatingMode, telemetry_keys as tk};

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn base_xml_window_config(
    month: u32,
    time_res_s: i64,
    start_day: u32,
    start_hour: u32,
    duration_hours: i64,
    cooling_hysteresis_c: Option<f64>,
) -> DwellingConfig {
    let offset_hours = match month {
        1 => 7,
        7 => 6,
        _ => panic!("test months are January and July"),
    };
    let mut air_conditioner = serde_json::json!({
        "setpoint": {"cooling_setpoint_c": 24.0},
    });
    if let Some(hysteresis_c) = cooling_hysteresis_c {
        air_conditioner
            .as_object_mut()
            .expect("the AC override is an object")
            .insert("hysteresis_c".to_string(), serde_json::json!(hysteresis_c));
    }
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: FixedOffset::east_opt(offset_hours * 3600)
                    .unwrap()
                    .with_ymd_and_hms(2018, month, start_day, start_hour, 0, 0)
                    .unwrap(),
                duration: Duration::hours(duration_hours),
                time_res: Duration::seconds(time_res_s),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::default(),
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            Some(serde_json::json!({"Air Conditioner": air_conditioner})),
            1,
            None,
        ),
        zone_manifest: None,
    }
}

/// The default five-day base.xml window: January 1 for the furnace and
/// July 28 for the AC, midnight local standard time.
fn base_xml_config(month: u32, time_res_s: i64) -> DwellingConfig {
    let start_day = match month {
        1 => 1,
        7 => 28,
        _ => panic!("test months are January and July"),
    };
    base_xml_window_config(month, time_res_s, start_day, 0, 120, None)
}

/// The conditioned zone's min and max over the run.
fn conditioned_zone_range(dwelling: &mut Dwelling) -> (f64, f64) {
    let mut zone_min_c = f64::INFINITY;
    let mut zone_max_c = f64::NEG_INFINITY;
    for _ in 0..dwelling.clock.total_steps() {
        let step = dwelling.step().expect("step");
        // The conditioned zone only: the unconditioned attic's excursions
        // are not the HVAC's holding band.
        for (zone, temp_c) in &step.zone_temperatures_c {
            if zone.0 != 1 {
                continue;
            }
            zone_min_c = zone_min_c.min(*temp_c);
            zone_max_c = zone_max_c.max(*temp_c);
        }
    }
    (zone_min_c, zone_max_c)
}

/// The zone stays inside the comfort envelope the two units hold: the
/// heating setpoint 20 C (the furnace's band floor 19.2 C) and the cooling
/// setpoint 24.0 C set by override (the AC's band top 24.8 C). Tolerances,
/// stated per resolution: 0.6 C at 60 s and 900 s (the band-relative
/// fraction's within-step transient, the ideal dispatch's persistence error
/// at 900 s); 1.7 C at 3600 s, where the ideal dispatch's non-HVAC estimate
/// rides the hour's solar ramp and the July peak runs the AC at its capacity
/// limit (the same plateau the whole-step cycling produced). Between the
/// bands the zone free-floats on its gains with both units correctly off.
#[test]
fn base_xml_zone_holds_the_comfort_envelope_at_every_resolution() {
    const TOLERANCE_BY_RES_S: [(i64, f64); 3] = [(60, 0.6), (900, 0.6), (3600, 1.7)];
    const LOW_C: f64 = 19.2;
    const HIGH_C: f64 = 24.8;
    for (month, season) in [(1, "heating"), (7, "cooling")] {
        for (time_res_s, tolerance_c) in TOLERANCE_BY_RES_S {
            let mut dwelling = Dwelling::from_config(base_xml_config(month, time_res_s))
                .unwrap_or_else(|err| panic!("{season} at {time_res_s} s: build: {err}"));
            let (zone_min_c, zone_max_c) = conditioned_zone_range(&mut dwelling);
            assert!(
                zone_min_c >= LOW_C - tolerance_c && zone_max_c <= HIGH_C + tolerance_c,
                "{season} at {time_res_s} s: the zone must hold the comfort envelope \
                 ({:.2}..{:.2} C) within the stated {tolerance_c} C tolerance, got \
                 {zone_min_c:.3}..{zone_max_c:.3} C",
                LOW_C,
                HIGH_C
            );
        }
    }
}

/// The cycling path's delivered energy matches the continuous-capacity
/// integral: the same July week at 60 s (the cycling fraction) and at 900 s
/// (the ideal capacity, the continuous hold) delivers the same cooling
/// energy within 5 % - the part-load degradation's share plus the
/// resolution's sampling difference.
#[test]
fn cycling_path_energy_matches_the_ideal_paths_integral_over_a_week() {
    let mut energy_by_res = [0.0_f64; 2];
    for (i, time_res_s) in [60_i64, 900].into_iter().enumerate() {
        let mut dwelling = Dwelling::from_config(base_xml_config(7, time_res_s)).expect("build");
        let dt_hours = time_res_s as f64 / 3600.0;
        for _ in 0..dwelling.clock.total_steps() {
            let step = dwelling.step().expect("step");
            energy_by_res[i] += step.hvac_cooling_w / 1000.0 * dt_hours;
        }
    }
    let (cycling_kwh, ideal_kwh) = (energy_by_res[0], energy_by_res[1]);
    let rel = (cycling_kwh - ideal_kwh) / ideal_kwh;
    assert!(
        rel.abs() < 0.05,
        "the cycling path's cooling energy ({cycling_kwh:.2} kWh) must match the \
         ideal path's integral ({ideal_kwh:.2} kWh) within 5 %, got {rel:.3}"
    );
}

/// Delivered thermal energy over a base.xml window, in kWh, for both axes.
fn delivered_energy_kwh(
    month: u32,
    time_res_s: i64,
    start_day: u32,
    start_hour: u32,
    duration_hours: i64,
) -> (f64, f64) {
    let mut dwelling = Dwelling::from_config(base_xml_window_config(
        month,
        time_res_s,
        start_day,
        start_hour,
        duration_hours,
        None,
    ))
    .unwrap_or_else(|err| panic!("month {month} at {time_res_s} s: build: {err}"));
    let dt_hours = time_res_s as f64 / 3600.0;
    let mut cooling_kwh = 0.0;
    let mut heating_kwh = 0.0;
    for _ in 0..dwelling.clock.total_steps() {
        let step = dwelling.step().expect("the base.xml window steps");
        cooling_kwh += step.hvac_cooling_w / 1000.0 * dt_hours;
        heating_kwh += step.hvac_heating_w / 1000.0 * dt_hours;
    }
    (cooling_kwh, heating_kwh)
}

/// The assembled dwelling's delivering energy is resolution-invariant in both
/// cooling and heating: every resolution from 1 s to 900 s lands within 5 % of
/// the 900 s delivered energy over the same active window, and the old
/// artificial 240 s to 300 s control-law cliff is gone: the two resolutions
/// agree within 1.5 %.
#[test]
fn resolution_sweep_keeps_cooling_and_heating_energy_within_five_percent_of_900s() {
    const RESOLUTIONS_S: [i64; 6] = [1, 60, 120, 240, 300, 900];
    for (season, month, start_day, start_hour, cooling) in
        [("heating", 1, 1, 0, false), ("cooling", 7, 28, 12, true)]
    {
        let energies: Vec<f64> = RESOLUTIONS_S
            .iter()
            .map(|&time_res_s| {
                let (cooling_kwh, heating_kwh) =
                    delivered_energy_kwh(month, time_res_s, start_day, start_hour, 6);
                let energy = if cooling { cooling_kwh } else { heating_kwh };
                assert!(
                    energy > 0.0,
                    "{season} at {time_res_s} s: the active sweep window must deliver energy"
                );
                energy
            })
            .collect();
        let reference = energies[RESOLUTIONS_S.len() - 1];
        for (time_res_s, energy) in RESOLUTIONS_S.iter().zip(&energies) {
            let rel = (energy - reference) / reference;
            assert!(
                rel.abs() < 0.05,
                "{season} at {time_res_s} s: delivered energy {energy:.4} kWh must stay \
                 within 5 % of the 900 s {reference:.4} kWh, got {rel:+.4}"
            );
        }
        let e240 = energies[3];
        let e300 = energies[4];
        let cliff = (e240 - e300).abs() / e300;
        assert!(
            cliff < 0.015,
            "{season}: the 240 s to 300 s energy step {cliff:.4} must stay below 1.5 % \
             (240 s {e240:.4} kWh, 300 s {e300:.4} kWh)"
        );
    }
}

/// Cooling energy is invariant to the thermostat's hysteresis band once the
/// 60 s and 900 s runs both use solver-driven load-to-setpoint control: each
/// of 0.5, 1.0, and 2.0 C at 60 s sits strictly within 5 % of its 900 s
/// counterpart over the July week.
#[test]
fn cooling_energy_is_hysteresis_invariant_at_60s_against_900s() {
    for hysteresis_c in [0.5, 1.0, 2.0] {
        let mut cooling_kwh = [0.0_f64; 2];
        for (index, time_res_s) in [60_i64, 900].into_iter().enumerate() {
            let config = base_xml_window_config(7, time_res_s, 28, 0, 120, Some(hysteresis_c));
            let mut dwelling = Dwelling::from_config(config).unwrap_or_else(|err| {
                panic!("hysteresis {hysteresis_c} C at {time_res_s} s: build: {err}")
            });
            let dt_hours = time_res_s as f64 / 3600.0;
            for _ in 0..dwelling.clock.total_steps() {
                let step = dwelling.step().expect("the July week steps");
                cooling_kwh[index] += step.hvac_cooling_w / 1000.0 * dt_hours;
            }
        }
        let rel = (cooling_kwh[0] - cooling_kwh[1]) / cooling_kwh[1];
        assert!(
            cooling_kwh[1] > 0.0,
            "hysteresis {hysteresis_c} C: the July window must cool"
        );
        assert!(
            rel.abs() < 0.05,
            "hysteresis {hysteresis_c} C: 60 s cooling {:.4} kWh must stay within 5 % of \
             the 900 s {:.4} kWh, got {rel:+.4}",
            cooling_kwh[0],
            cooling_kwh[1]
        );
    }
}

fn delivering_equipment<'a>(
    dwelling: &'a Dwelling,
    end_use: &hares_types::EndUse,
) -> &'a dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| &eq.descriptor().end_use == end_use)
        .map(|eq| eq.as_ref())
        .unwrap_or_else(|| panic!("base.xml carries an equipment serving {end_use:?}"))
}

fn assert_close(actual: f64, expected: f64, label: &str) {
    let scale = actual.abs().max(expected.abs()).max(1.0);
    assert!(
        (actual - expected).abs() <= 1e-6 * scale,
        "{label}: {actual} vs {expected}"
    );
}

/// The 60 s units modulate fractionally and meter consistently: the furnace
/// and the AC both land strictly inside (0, 1) on delivering steps, their
/// runtime fractions carry the part-load degradation (RTF = PLR / PLF), and
/// each unit's delivered thermal output and electric/fuel flows agree with
/// the step's metered HVAC channels and published telemetry.
#[test]
fn fine_timestep_units_modulate_and_meter_consistently_at_60s() {
    use hares_types::{EndUse, telemetry_keys as tk};

    // January: the gas furnace.
    let mut dwelling = Dwelling::from_config(base_xml_config(1, 60)).expect("build");
    let mut furnace_on = 0usize;
    let mut furnace_modulating = 0usize;
    for _ in 0..dwelling.clock.total_steps() {
        let step = dwelling.step().expect("January step");
        if step.hvac_heating_w <= 1e-6 {
            continue;
        }
        let furnace = delivering_equipment(&dwelling, &EndUse::HVAC_HEATING);
        let telemetry = furnace.telemetry();
        let rtf = telemetry.get(tk::RUNTIME_FRACTION).unwrap_or(0.0);
        let plr = telemetry.get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
        let plf = telemetry.get(tk::PART_LOAD_FACTOR).unwrap_or(1.0);
        assert!(
            rtf > 0.0 && plr > 0.0 && plf > 0.0,
            "furnace delivers with positive telemetry"
        );
        assert!(
            (rtf - plr / plf).abs() < 1e-6,
            "the furnace runtime fraction must be PLR/PLF: rtf={rtf} plr={plr} plf={plf}"
        );
        furnace_on += 1;
        if (0.0..1.0).contains(&rtf) {
            furnace_modulating += 1;
        }
        let flows = &furnace.core_output().flows;
        let thermal_w = flows
            .thermal_output_w
            .expect("furnace publishes thermal output");
        assert_close(
            thermal_w,
            step.hvac_heating_w,
            "furnace thermal output vs step HVAC heating",
        );
        let telemetry_thermal = telemetry
            .get(tk::THERMAL_OUTPUT_W)
            .expect("furnace thermal telemetry");
        assert_close(
            telemetry_thermal,
            step.hvac_heating_w,
            "furnace telemetry vs step heating",
        );
        let fuel_w = flows
            .fuel_w
            .expect("gas furnace publishes fuel flow")
            .consumption_w;
        assert_close(
            fuel_w,
            step.gas_power_w,
            "furnace fuel flow vs step gas power",
        );
        let telemetry_fuel = telemetry
            .get(tk::FUEL_INPUT_W)
            .expect("furnace fuel telemetry");
        assert_close(
            telemetry_fuel,
            fuel_w,
            "furnace fuel telemetry vs fuel flow",
        );
        let electric_w = flows
            .electric_w
            .map(|power| power.net_consumption_w())
            .expect("furnace publishes electric flow");
        let telemetry_electric = telemetry
            .get(tk::ELECTRIC_KW)
            .expect("furnace electric telemetry");
        assert_close(
            telemetry_electric,
            electric_w,
            "furnace electric telemetry vs electric flow",
        );
    }
    assert!(
        furnace_on > 100,
        "a January week must run the furnace on many steps: {furnace_on}"
    );
    assert!(
        furnace_modulating > 0,
        "the 60 s furnace must modulate (0 < RTF < 1) on delivering steps: \
         {furnace_modulating} of {furnace_on}"
    );

    // July: the central AC.
    let mut dwelling = Dwelling::from_config(base_xml_config(7, 60)).expect("build");
    let mut ac_checked = 0usize;
    let mut ac_modulating = 0usize;
    for _ in 0..dwelling.clock.total_steps() {
        let step = dwelling.step().expect("July step");
        if step.hvac_cooling_w <= 1e-6 {
            continue;
        }
        let ac = delivering_equipment(&dwelling, &EndUse::HVAC_COOLING);
        let telemetry = ac.telemetry();
        let rtf = telemetry.get(tk::RUNTIME_FRACTION).unwrap_or(0.0);
        let plr = telemetry.get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
        let plf = telemetry.get(tk::PART_LOAD_FACTOR).unwrap_or(1.0);
        assert!(
            rtf > 0.0 && plr > 0.0 && plf > 0.0,
            "AC delivers with positive telemetry"
        );
        assert!(
            plf <= 1.0,
            "the AC part-load factor is a degradation factor in (0, 1], got {plf}"
        );
        assert!(
            (rtf - plr / plf).abs() < 1e-6,
            "the AC runtime fraction must be PLR/PLF (EnergyPlus DXCoils.cc:9859): \
             rtf={rtf} plr={plr} plf={plf}"
        );
        ac_checked += 1;
        if (0.0..1.0).contains(&rtf) {
            ac_modulating += 1;
        }
        let flows = &ac.core_output().flows;
        let thermal_w = flows.thermal_output_w.expect("AC publishes thermal output");
        let sensible_w = flows
            .sensible_cooling_w
            .expect("AC publishes sensible cooling");
        let latent_w = flows.latent_cooling_w.unwrap_or(0.0);
        let fan_heat_w = telemetry
            .get(tk::FAN_HEAT_W)
            .expect("AC fan heat telemetry");
        let coil_sensible_w = telemetry
            .get(tk::COIL_SENSIBLE_COOLING_W)
            .expect("AC pre-duct coil sensible telemetry");
        let delivery_effectiveness = -sensible_w / coil_sensible_w;
        assert!(
            delivery_effectiveness > 0.0 && delivery_effectiveness <= 1.0,
            "the AC pre-to-post-duct sensible ratio is a delivery effectiveness in (0, 1], \
             got {delivery_effectiveness}"
        );
        assert_close(
            -telemetry
                .get(tk::SENSIBLE_COOLING_W)
                .expect("AC sensible telemetry"),
            sensible_w,
            "AC sensible telemetry vs sensible flow",
        );
        // Delivered zone sensible cooling is the post-duct coil sensible less
        // the fan heat carried at the same delivery effectiveness.
        assert_close(
            -sensible_w - fan_heat_w * delivery_effectiveness,
            step.hvac_cooling_w,
            "AC net sensible cooling (fan heat deducted) vs step HVAC cooling",
        );
        assert_close(
            telemetry.get(tk::FAN_KW).expect("AC fan telemetry"),
            fan_heat_w,
            "AC fan electric telemetry vs published fan heat",
        );
        assert_close(
            thermal_w,
            sensible_w + latent_w + fan_heat_w * delivery_effectiveness,
            "AC thermal output equals its sensible plus latent delivery net of fan heat",
        );
        assert_close(
            -telemetry
                .get(tk::LATENT_COOLING_W)
                .expect("AC latent telemetry"),
            latent_w,
            "AC latent telemetry vs latent flow",
        );
        let electric_w = flows
            .electric_w
            .map(|power| power.net_consumption_w())
            .expect("AC publishes electric flow");
        let telemetry_electric = telemetry
            .get(tk::ELECTRIC_KW)
            .expect("AC electric telemetry");
        assert_close(
            telemetry_electric,
            electric_w,
            "AC electric telemetry vs electric flow",
        );
        assert!(
            electric_w > 0.0,
            "a cooling AC deliver step must draw electric power, got {electric_w} W"
        );
    }
    assert!(
        ac_checked > 0,
        "the July run must deliver AC cooling to pin the degradation relation"
    );
    assert!(
        ac_modulating > 0,
        "the 60 s AC must modulate (0 < RTF < 1) on delivering steps: \
         {ac_modulating} of {ac_checked}"
    );
}

/// Ordinary 60 s dwelling runs under both heating and cooling seasons reach
/// their setpoints through the solver-driven path with no unexpected
/// ideal-capacity starvation: the equipment health counter stays zero.
#[test]
fn ordinary_60s_dwelling_runs_report_zero_unsolved_ideal_capacity_steps() {
    for (month, start_day, season) in [(1, 1, "heating"), (7, 28, "cooling")] {
        let mut dwelling =
            Dwelling::from_config(base_xml_window_config(month, 60, start_day, 0, 24, None))
                .unwrap_or_else(|err| panic!("{season} 60 s dwelling: build: {err}"));
        let mut delivered_w = 0.0;
        for _ in 0..dwelling.clock.total_steps() {
            let step = dwelling.step().expect("the ordinary 60 s dwelling steps");
            delivered_w += step.hvac_heating_w + step.hvac_cooling_w;
        }
        assert!(
            delivered_w > 0.0,
            "{season}: the 60 s day must condition the zone"
        );
        assert_eq!(
            dwelling.health().ideal_capacity_unsolved_steps,
            0,
            "{season}: an ordinary 60 s dwelling run must have no starved ideal-capacity step"
        );
    }
}

fn heating_equipment_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_HEATING)
        .map(|eq| eq.descriptor().name.clone())
        .expect("the assembled dwelling carries a heating unit")
}

fn force_heating_setpoint(dwelling: &mut Dwelling, name: &str, setpoint_c: f64) {
    dwelling.apply_control(
        name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(setpoint_c),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );
}

fn heating_telemetry(dwelling: &Dwelling, key: &str) -> f64 {
    delivering_equipment(dwelling, &EndUse::HVAC_HEATING)
        .telemetry()
        .get(key)
        .unwrap_or_else(|| panic!("the heating unit publishes '{key}'"))
}

fn air_conditioner_hpxml() -> String {
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        r#"<PrimarySystems>
             <PrimaryCoolingSystem idref="CoolingSystem1"/>
           </PrimarySystems>
           <CoolingSystem>
             <SystemIdentifier id="CoolingSystem1"/>
             <CoolingSystemType>central air conditioner</CoolingSystemType>
             <CoolingSystemFuel>electricity</CoolingSystemFuel>
             <CoolingCapacity>24000.0</CoolingCapacity>
             <CompressorType>single stage</CompressorType>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>13.0</Value></AnnualCoolingEfficiency>
             <SensibleHeatFraction>0.73</SensibleHeatFraction>
           </CoolingSystem>"#,
        50.0,
        75.0,
    ))
}

fn cooling_equipment_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .map(|eq| eq.descriptor().name.clone())
        .expect("the assembled dwelling carries a cooling unit")
}

fn cooling_telemetry(dwelling: &Dwelling, key: &str) -> f64 {
    delivering_equipment(dwelling, &EndUse::HVAC_COOLING)
        .telemetry()
        .get(key)
        .unwrap_or_else(|| panic!("the cooling unit publishes '{key}'"))
}

fn cooling_flow_w(dwelling: &Dwelling) -> f64 {
    -delivering_equipment(dwelling, &EndUse::HVAC_COOLING)
        .core_output()
        .flows
        .thermal_output_w
        .unwrap_or(0.0)
}

fn force_cooling_setpoint(dwelling: &mut Dwelling, name: &str, setpoint_c: f64) {
    dwelling.apply_control(
        name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(5.0),
            cooling_setpoint_c: Some(setpoint_c),
            deadband_c: None,
        },
    );
}

fn air_conditioner_with_lockouts(overrides: serde_json::Value) -> (tempfile::TempDir, Dwelling) {
    let hpxml = air_conditioner_hpxml();
    let (dir, mut dwelling) =
        hvac_assembled::build_with_overrides_at(&hpxml, 40.0, overrides, Duration::seconds(60));
    let name = cooling_equipment_name(&dwelling);
    force_cooling_setpoint(&mut dwelling, &name, 20.0);
    (dir, dwelling)
}

/// Min-on, min-off, and min-cycle lockouts hold across 60 s steps: the
/// thermostat mode stays latched past the setpoint-driven transition until
/// its configured elapsed time, and the cooling delivery follows the latch.
#[test]
fn min_on_off_and_cycle_lockouts_hold_across_60s_steps() {
    // min_on: raising the cooling setpoint inside the configured "on" window
    // keeps the Cooling mode latched for the full 180 s, then releases.
    let (_dir, mut min_on) = air_conditioner_with_lockouts(serde_json::json!({
        "Air Conditioner": {"setpoint": {"min_on_time_s": 180.0}},
    }));
    let name = cooling_equipment_name(&min_on);
    min_on.step().expect("min_on warm step");
    assert!(
        cooling_flow_w(&min_on) > 0.0,
        "the forced cooling call must run"
    );
    force_cooling_setpoint(&mut min_on, &name, 35.0);
    let mut min_on_durations = Vec::new();
    for _ in 0..3 {
        min_on.step().expect("min_on step");
        min_on_durations.push(cooling_telemetry(&min_on, tk::MODE_DURATION_S));
    }
    assert!(
        min_on_durations[0] >= 60.0 && min_on_durations[1] >= 120.0,
        "min_on=180 must hold the Cooling mode across the 60 s and 120 s steps: \
         {min_on_durations:?}"
    );
    assert!(
        min_on_durations[2] == 0.0,
        "min_on=180 must release the Cooling mode at the 180 s step: {min_on_durations:?}"
    );

    // min_off: after the unit releases to off, a renewed call stays off for
    // the configured 180 s before cooling resumes.
    let (_dir, mut min_off) = air_conditioner_with_lockouts(serde_json::json!({
        "Air Conditioner": {"setpoint": {"min_off_time_s": 180.0}},
    }));
    let name = cooling_equipment_name(&min_off);
    min_off.step().expect("min_off warm step");
    force_cooling_setpoint(&mut min_off, &name, 35.0);
    min_off.step().expect("the off step");
    assert_eq!(
        cooling_flow_w(&min_off),
        0.0,
        "the high setpoint must stop cooling delivery"
    );
    force_cooling_setpoint(&mut min_off, &name, 20.0);
    let mut min_off_deliveries = Vec::new();
    for _ in 0..4 {
        min_off.step().expect("min_off step");
        min_off_deliveries.push(cooling_flow_w(&min_off));
    }
    assert_eq!(
        (min_off_deliveries[0], min_off_deliveries[1]),
        (0.0, 0.0),
        "min_off=180 must hold the renewed call off for two 60 s steps: \
         {min_off_deliveries:?}"
    );
    assert!(
        min_off_deliveries[2] > 0.0,
        "the renewed call must cool once the 180 s min-off elapses: {min_off_deliveries:?}"
    );

    // min_cycle: the configured cycle time gates both the off and the renewed
    // on transition across the fine steps.
    let (_dir, mut min_cycle) = air_conditioner_with_lockouts(serde_json::json!({
        "Air Conditioner": {"setpoint": {"min_cycle_time_s": 180.0}},
    }));
    let name = cooling_equipment_name(&min_cycle);
    min_cycle.step().expect("cycle warm step");
    force_cooling_setpoint(&mut min_cycle, &name, 35.0);
    let mut cycle_durations = Vec::new();
    for _ in 0..2 {
        min_cycle.step().expect("cycle off attempt step");
        cycle_durations.push(cooling_telemetry(&min_cycle, tk::MODE_DURATION_S));
    }
    assert!(
        cycle_durations[0] >= 60.0 && cycle_durations[1] >= 120.0,
        "min_cycle=180 must block the Cooling to Deadband transition through 120 s: \
         {cycle_durations:?}"
    );
    min_cycle.step().expect("cycle release step");
    force_cooling_setpoint(&mut min_cycle, &name, 20.0);
    let mut cycle_deliveries = Vec::new();
    for _ in 0..4 {
        min_cycle.step().expect("cycle on attempt step");
        cycle_deliveries.push(cooling_flow_w(&min_cycle));
    }
    assert_eq!(
        (cycle_deliveries[0], cycle_deliveries[1]),
        (0.0, 0.0),
        "min_cycle=180 must also hold the renewed call off until its window elapses: \
         {cycle_deliveries:?}"
    );
    assert!(
        cycle_deliveries[2] > 0.0,
        "the renewed call must cool once the 180 s cycle window elapses: \
         {cycle_deliveries:?}"
    );
}

/// The compressor's outdoor-air lockout keeps the heat pump off at 60 s while
/// permitting the same call above the configured threshold.
#[test]
fn compressor_outdoor_air_lockout_blocks_60s_heating() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(12000.0);
    let overrides = serde_json::json!({
        "ASHP Heater": {
            "hp_lockout_temp_c": 10.0,
            "er_lockout_temp_c": -50.0,
            "backup_capacity_w": 0.0,
        }
    });
    let mut totals = Vec::new();
    for outdoor_c in [0.0_f64, 20.0] {
        let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
            &hpxml,
            outdoor_c,
            overrides.clone(),
            Duration::seconds(60),
        );
        let name = heating_equipment_name(&dwelling);
        force_heating_setpoint(&mut dwelling, &name, 30.0);
        let mut heating_w = 0.0;
        for _ in 0..4 {
            let step = dwelling.step().expect("the lockout step completes");
            heating_w += step.hvac_heating_w;
        }
        totals.push(heating_w);
    }
    assert_eq!(
        totals[0], 0.0,
        "outdoor 0 C is below hp_lockout 10 C: no compressor heating may run, got {} W",
        totals[0]
    );
    assert!(
        totals[1] > 0.0,
        "outdoor 20 C is above hp_lockout 10 C: the same call must heat, got {} W",
        totals[1]
    );
}

/// The backup element's outdoor-air lockout suppresses electric-resistance
/// heat at 60 s when the outdoor temperature is not below the configured
/// threshold, while the allowed run engages the backup.
#[test]
fn electric_resistance_outdoor_lockout_blocks_60s_backup() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(4000.0);
    let mut er_capacities = Vec::new();
    for er_lockout_c in [-50.0_f64, 100.0] {
        let overrides = serde_json::json!({
            "ASHP Heater": {
                "hp_lockout_temp_c": -50.0,
                "er_lockout_temp_c": er_lockout_c,
                "er_hard_lockout_time_s": 0.0,
                "er_soft_lockout_time_s": 0.0,
                "er_setpoint_offset_c": 0.0,
            }
        });
        let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
            &hpxml,
            -20.0,
            overrides,
            Duration::seconds(60),
        );
        let name = heating_equipment_name(&dwelling);
        force_heating_setpoint(&mut dwelling, &name, 30.0);
        let mut peak_er_w = 0.0_f64;
        for _ in 0..6 {
            dwelling.step().expect("the ER lockout step completes");
            peak_er_w = peak_er_w.max(heating_telemetry(&dwelling, tk::ER_CAPACITY_W));
        }
        er_capacities.push(peak_er_w);
    }
    assert_eq!(
        er_capacities[0], 0.0,
        "outdoor -20 C is not below an er_lockout of -50 C: the backup must stay off, got {} W",
        er_capacities[0]
    );
    assert!(
        er_capacities[1] > 0.0,
        "outdoor -20 C is below an er_lockout of 100 C: the saturated unit must fire backup, \
         got {} W",
        er_capacities[1]
    );
}

/// The assembled 60 s heat pump runs its defrost model below freezing: a
/// defrost-active step publishes the frost derate and extra defrost draw.
#[test]
fn defrost_runs_on_assembled_60s_heat_pump() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(6000.0);
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
        &hpxml,
        -10.0,
        serde_json::json!({"ASHP Heater": {"er_lockout_temp_c": 100.0}}),
        Duration::seconds(60),
    );
    let name = heating_equipment_name(&dwelling);
    force_heating_setpoint(&mut dwelling, &name, 30.0);
    let mut defrost_steps = 0usize;
    let mut derated = false;
    for _ in 0..120 {
        dwelling.step().expect("the defrost step completes");
        if heating_telemetry(&dwelling, tk::DEFROST_ACTIVE) > 0.5 {
            defrost_steps += 1;
            if heating_telemetry(&dwelling, tk::DEFROST_CAPACITY_MULTIPLIER) < 1.0 {
                derated = true;
            }
        }
    }
    assert!(
        defrost_steps > 0,
        "the sub-freezing 60 s run must activate the defrost model on some step"
    );
    assert!(
        derated,
        "a defrost-active step must publish a capacity multiplier below 1.0"
    );
}

/// A 60 s call above the unit's capacity saturates at the top stage with full
/// part-load ratio, full runtime fraction, and no part-load degradation.
#[test]
fn saturation_reaches_the_top_stage_at_60s() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(4000.0);
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
        &hpxml,
        -20.0,
        serde_json::json!({"ASHP Heater": {
            "er_lockout_temp_c": 100.0,
            "hp_lockout_temp_c": -50.0,
        }}),
        Duration::seconds(60),
    );
    let name = heating_equipment_name(&dwelling);
    force_heating_setpoint(&mut dwelling, &name, 30.0);
    let mut saturated_steps = 0usize;
    for _ in 0..12 {
        dwelling.step().expect("the saturation step completes");
        let mode = heating_operating_mode(&dwelling);
        if matches!(
            mode,
            OperatingMode::HeatingHPAndER | OperatingMode::HeatingHP
        ) && heating_telemetry(&dwelling, tk::PART_LOAD_RATIO) >= 1.0
        {
            assert!(
                heating_telemetry(&dwelling, tk::RUNTIME_FRACTION) >= 1.0 - 1e-9,
                "a saturated heating step must run continuously"
            );
            assert!(
                heating_telemetry(&dwelling, tk::PART_LOAD_FACTOR) >= 1.0 - 1e-9,
                "a saturated heating step carries no part-load degradation"
            );
            saturated_steps += 1;
        }
    }
    assert!(
        saturated_steps > 0,
        "the above-capacity 60 s call must saturate the compressor on some step"
    );
}

fn heating_operating_mode(dwelling: &Dwelling) -> OperatingMode {
    delivering_equipment(dwelling, &EndUse::HVAC_HEATING)
        .core_output()
        .state
        .operating_mode
        .unwrap_or(OperatingMode::Off)
}

/// External controls at 60 s keep their contracts and precedence: each
/// multiplier scales the deliver step, PowerLimit caps the electric draw,
/// ModeOverride and DemandResponse suppress it, and the combined multipliers
/// compose while an explicit Off or grid emergency wins.
#[test]
fn external_controls_act_and_precede_at_60s() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(12000.0);
    let overrides = serde_json::json!({
        "ASHP Heater": {
            "hp_lockout_temp_c": -50.0,
            "er_lockout_temp_c": -100.0,
            "backup_capacity_w": 0.0,
        }
    });
    let build = || {
        let (_dir, mut dwelling) = hvac_assembled::build_with_overrides_at(
            &hpxml.clone(),
            -20.0,
            overrides.clone(),
            Duration::seconds(60),
        );
        let name = heating_equipment_name(&dwelling);
        force_heating_setpoint(&mut dwelling, &name, 30.0);
        dwelling.step().expect("the controlled warm-up step");
        (dwelling, name)
    };
    let (mut baseline, _name) = build();
    let baseline_step = baseline.step().expect("the baseline step");
    let baseline_heat = baseline_step.hvac_heating_w;
    let baseline_electric = heating_telemetry(&baseline, tk::ELECTRIC_KW);
    assert!(
        baseline_heat > 0.0 && baseline_electric > 0.0,
        "the baseline 60 s call must heat: {baseline_heat} W, {baseline_electric} W"
    );

    let run_with = |signals: Vec<ControlSignal>, steps: usize| -> Vec<(f64, f64, f64)> {
        let (mut dwelling, name) = build();
        for signal in signals {
            dwelling.apply_control(&name, signal);
        }
        let mut observed = Vec::new();
        for _ in 0..steps {
            let step = dwelling.step().expect("the controlled step completes");
            observed.push((
                step.hvac_heating_w,
                heating_telemetry(&dwelling, tk::ELECTRIC_KW),
                heating_telemetry(&dwelling, tk::CRANKCASE_KW),
            ));
        }
        observed
    };

    let scaled = run_with(vec![ControlSignal::LoadFraction { fraction: 0.5 }], 1);
    let load_ratio = scaled[0].0 / baseline_heat;
    assert!(
        (0.45..=0.55).contains(&load_ratio),
        "LoadFraction 0.5 must halve the 60 s heating delivery, got ratio {load_ratio}"
    );

    let scaled = run_with(
        vec![ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: None,
        }],
        1,
    );
    let duty_ratio = scaled[0].0 / baseline_heat;
    assert!(
        (0.45..=0.55).contains(&duty_ratio),
        "DutyCycle 0.5 must halve the 60 s heating delivery, got ratio {duty_ratio}"
    );

    let scaled = run_with(
        vec![ControlSignal::MaxCapacityFraction { fraction: 0.25 }],
        1,
    );
    assert!(
        scaled[0].0 <= baseline_heat * 0.5,
        "MaxCapacityFraction 0.25 must cap the 60 s heating delivery below half the \
         baseline: {:.2} W vs {:.2} W",
        scaled[0].0,
        baseline_heat
    );

    let power_cap = baseline_electric * 0.5;
    let limited = run_with(
        vec![ControlSignal::PowerLimit {
            max_power_w: power_cap,
            ramp_rate_w_per_s: None,
        }],
        1,
    );
    assert!(
        limited[0].1 - limited[0].2 <= power_cap * 1.01 + 1e-6,
        "PowerLimit {power_cap:.3} W must cap the 60 s compressor/fan draw \
         (crankcase standby sits outside the cap), got {:.3} W total with {:.3} W crankcase",
        limited[0].1,
        limited[0].2
    );
    assert!(
        limited[0].0 < baseline_heat,
        "a power-capped unit must deliver less heat than the uncapped baseline"
    );

    let forced_off = run_with(
        vec![ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        }],
        1,
    );
    assert_eq!(
        forced_off[0].0, 0.0,
        "ModeOverride Off must suppress the 60 s heating step"
    );

    let shed = run_with(
        vec![ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: Some(120.0),
        }],
        3,
    );
    assert_eq!(
        (shed[0].0, shed[1].0),
        (0.0, 0.0),
        "a 120 s GridEmergency covers both 60 s steps: {shed:?}"
    );
    assert!(
        shed[2].0 > 0.0,
        "the first step past the DR window must release heating: {shed:?}"
    );

    let composed = run_with(
        vec![
            ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: None,
                component: None,
            },
            ControlSignal::LoadFraction { fraction: 0.5 },
        ],
        1,
    );
    let composed_ratio = composed[0].0 / baseline_heat;
    assert!(
        (0.20..=0.30).contains(&composed_ratio),
        "DutyCycle 0.5 and LoadFraction 0.5 compose multiplicatively to 0.25, got {composed_ratio}"
    );

    let off_with_other_controls = run_with(
        vec![
            ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            ControlSignal::LoadFraction { fraction: 1.0 },
            ControlSignal::DutyCycle {
                on_fraction: 1.0,
                period_s: None,
                component: None,
            },
            ControlSignal::MaxCapacityFraction { fraction: 1.0 },
        ],
        1,
    );
    assert_eq!(
        off_with_other_controls[0].0, 0.0,
        "an explicit ModeOverride Off must win over the other controls"
    );

    let emergency_with_load = run_with(
        vec![
            ControlSignal::DemandResponse {
                level: hares_types::DRLevel::GridEmergency,
                duration_s: Some(60.0),
            },
            ControlSignal::LoadFraction { fraction: 1.0 },
        ],
        1,
    );
    assert_eq!(
        emergency_with_load[0].0, 0.0,
        "a GridEmergency must win over a full LoadFraction"
    );
}
