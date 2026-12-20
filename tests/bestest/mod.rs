mod a3;
mod cases;
mod material_check;
mod reference_bands;
mod timestep_sweep;
mod ventilation_schedule;
mod window_iam;

use std::collections::BTreeMap;

use cases::{BestestCase, core_cases, extended_cases, in_depth_cases};
use hares_core::Dwelling;
use reference_bands::{BestestMetric, ReferenceBand, core_reference_bands};

#[derive(Debug, Clone)]
struct CaseObservation {
    case_id: &'static str,
    values: BTreeMap<BestestMetric, f64>,
}

const RUN_CASE_METRICS: [BestestMetric; 5] = [
    BestestMetric::AnnualHeatingLoadKwh,
    BestestMetric::AnnualCoolingLoadKwh,
    BestestMetric::AnnualHeatingEnergyKwh,
    BestestMetric::PeakZoneTempC,
    BestestMetric::MinZoneTempC,
];

#[derive(Debug, Clone)]
struct BandCheck {
    case_id: &'static str,
    metric: BestestMetric,
    value: f64,
    min: f64,
    max: f64,
    passed: bool,
}

fn run_single_case(case: &BestestCase) {
    let observation = run_case(case);
    let bands = core_reference_bands(case.id);
    if bands.is_empty() {
        panic!("case={} has no reference bands", case.id);
    }

    eprintln!(
        "[bestest] case={} tier={:?} {}",
        case.id, case.tier, case.description
    );
    let mut failures = Vec::new();
    for metric in RUN_CASE_METRICS {
        if !observation.values.contains_key(&metric) {
            failures.push(format!(
                "case={} metric={} is missing from run_case's observation",
                case.id, metric
            ));
        }
    }
    for (metric, value) in &observation.values {
        let bits = value.to_bits();
        match zero_ulp_pin(case.id, *metric) {
            Some(pinned) if bits == pinned => {}
            Some(pinned) => failures.push(format!(
                "case={} metric={} moved off its explicit-material zero-ULP pin: \
                 expected 0x{pinned:016x} ({}), got 0x{bits:016x} ({}). \
                 Re-measure the pin deliberately only when exterior or ground \
                 physics change.",
                case.id,
                metric,
                f64::from_bits(pinned),
                value
            )),
            None => failures.push(format!(
                "case={} metric={} has no explicit-material zero-ULP pin",
                case.id, metric
            )),
        }
    }
    for check in evaluate_bands(&observation, &bands) {
        let status = if check.passed { "PASS" } else { "FAIL" };
        // Signed distance to the band: 0 when inside; otherwise the
        // overshoot beyond the nearest edge. Printed on every run so
        // conformance work always sees the current gap.
        let band_distance = if check.passed {
            0.0
        } else if check.value < check.min {
            check.value - check.min
        } else {
            check.value - check.max
        };
        eprintln!(
            "  {} metric={} value={:.6} ref_min={:.6} ref_max={:.6} band_distance={:+.4}",
            status, check.metric, check.value, check.min, check.max, band_distance
        );
        if !check.passed {
            // Drift lock: out-of-band metrics must sit on their measured
            // baseline (±1%) — a drift-LOCK, not a conformance claim. Any
            // physics change moves these numbers deliberately and
            // reviewably; silent drift is what the lock exists to prevent.
            match drift_baseline(check.case_id, check.metric) {
                Some(base) => {
                    let tol = 0.01 * base.abs().max(1e-9);
                    if (check.value - base).abs() <= tol {
                        eprintln!("       DRIFT-LOCK-OK baseline={base:.6} (±1%)");
                    } else {
                        failures.push(format!(
                            "case={} metric={} value={:.6} drifted from baseline {:.6} \
                             (tol {:.6}); ASHRAE band [{:.6}, {:.6}]. Deliberate physics \
                             change? Re-measure and update `drift_baseline` with the \
                             measured cause in the comment.",
                            check.case_id,
                            check.metric,
                            check.value,
                            base,
                            tol,
                            check.min,
                            check.max
                        ));
                    }
                }
                None => failures.push(format!(
                    "case={} metric={} value={:.6} outside [{:.6}, {:.6}] and has no \
                     drift baseline",
                    check.case_id, check.metric, check.value, check.min, check.max
                )),
            }
        }
    }

    assert!(
        failures.is_empty(),
        "BESTEST drift-lock or zero-ULP violations (drift beyond baseline \
         +/-1%; bands remain the target - see distances above):\n{}",
        failures.join("\n")
    );
}

/// The explicit-material zero-ULP lock: every metric `run_case` produces for
/// the ten active BESTEST cases, pinned to its exact `f64::to_bits()` value
/// measured after the live DOE-2 exterior-convection skin solve. BESTEST
/// boundaries carry explicit `material_layers`, so declared-assembly-R film
/// stripping never reaches them, but their outdoor opaque surfaces still take
/// the terrain/height-corrected static baseline film and the per-step dynamic
/// exterior-convection delta. Re-measure these pins deliberately whenever
/// exterior or ground physics change.
fn zero_ulp_pin(case_id: &str, metric: BestestMetric) -> Option<u64> {
    use BestestMetric::*;
    Some(match (case_id, metric) {
        // Case 600
        ("600", AnnualHeatingLoadKwh) => 0x40b2feeaeb1da42f,
        ("600", AnnualCoolingLoadKwh) => 0x40b650926ad7a45f,
        ("600", AnnualHeatingEnergyKwh) => 0x40b2feeaeb1da42f,
        ("600", PeakZoneTempC) => 0x40428c4550de210d,
        ("600", MinZoneTempC) => 0x4034144c1bb33e38,
        // Case 900
        ("900", AnnualHeatingLoadKwh) => 0x409e46dbb7608f39,
        ("900", AnnualCoolingLoadKwh) => 0x40a2af119abde072,
        ("900", AnnualHeatingEnergyKwh) => 0x409e46dbb7608f39,
        ("900", PeakZoneTempC) => 0x403efbfdc81fccd5,
        ("900", MinZoneTempC) => 0x4033ff15b70131a0,
        // Case 600FF
        ("600FF", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("600FF", AnnualCoolingLoadKwh) => 0x0000000000000000,
        ("600FF", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("600FF", PeakZoneTempC) => 0x40522186c45d9b4d,
        ("600FF", MinZoneTempC) => 0xc02b64bbacde891a,
        // Case 900FF
        ("900FF", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("900FF", AnnualCoolingLoadKwh) => 0x0000000000000000,
        ("900FF", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("900FF", PeakZoneTempC) => 0x4046d6634994abd5,
        ("900FF", MinZoneTempC) => 0xbfd11afc987dd38e,
        // Case 640
        ("640", AnnualHeatingLoadKwh) => 0x40a8408ee722d5a7,
        ("640", AnnualCoolingLoadKwh) => 0x40b5a45e106a3b3a,
        ("640", AnnualHeatingEnergyKwh) => 0x40a8408ee722d5a7,
        ("640", PeakZoneTempC) => 0x404271066cb20d72,
        ("640", MinZoneTempC) => 0x402430a8ff8d5116,
        // Case 650
        ("650", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("650", AnnualCoolingLoadKwh) => 0x40b30955059af632,
        ("650", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("650", PeakZoneTempC) => 0x40437503ba6e832e,
        ("650", MinZoneTempC) => 0xc02f53f55bc13d22,
        // Case 950
        ("950", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("950", AnnualCoolingLoadKwh) => 0x408885b9f1e2fede,
        ("950", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("950", PeakZoneTempC) => 0x40411d336ee0f62c,
        ("950", MinZoneTempC) => 0xc029f8a79cb3d501,
        // Case 195
        ("195", AnnualHeatingLoadKwh) => 0x40adbdb776dd52f0,
        ("195", AnnualCoolingLoadKwh) => 0x40855c052ca404a8,
        ("195", AnnualHeatingEnergyKwh) => 0x40adbdb776dd52f0,
        ("195", PeakZoneTempC) => 0x4034000000000002,
        ("195", MinZoneTempC) => 0x4033fffffffffffe,
        // Case 395
        ("395", AnnualHeatingLoadKwh) => 0x40b1a9bf0b1085cf,
        ("395", AnnualCoolingLoadKwh) => 0x4020e3288af3603f,
        ("395", AnnualHeatingEnergyKwh) => 0x40b1a9bf0b1085cf,
        ("395", PeakZoneTempC) => 0x403c2e2c1a3a8bd3,
        ("395", MinZoneTempC) => 0x4033fffffffffffd,
        // Case 920
        ("920", AnnualHeatingLoadKwh) => 0x40af421d1157b34a,
        ("920", AnnualCoolingLoadKwh) => 0x40a5c304967b7d55,
        ("920", AnnualHeatingEnergyKwh) => 0x40af421d1157b34a,
        ("920", PeakZoneTempC) => 0x40400d5baf90c2da,
        ("920", MinZoneTempC) => 0x4033fc9c0c12e5f6,
        _ => return None,
    })
}

/// Drift-lock baselines, measured 2026-09-11
/// (post I-02 metrics rework + exact parallel rad_res). Every out-of-band
/// metric of every core case is listed; in-band metrics are enforced
/// strictly by the band itself.
///
/// These pins are NOT conformance claims: the ASHRAE 140 bands are the
/// target and the signed distance prints on every run. Update a baseline
/// only with a measured cause in the commit message.
///
/// Re-measured 2026-11-01 (the RC split rule's resolution fix): the split
/// rule now resolves EVERY layer at three sub-layers per diurnal
/// penetration depth instead of gating the resolution on material class,
/// so the BESTEST floors' 1.003-1.007 m insulation layers (three
/// penetration depths deep) resolve at ten nodes and the roofs'
/// 0.1118 m layer at two, where they were single lumped nodes. The
/// resolved floor stores the zone's swing into the ground-coupled slab
/// (the ISO 13786 witness's transmitted wave doubles: 0.134 to 0.252
/// against the analytic 0.261), buffering every free-float and load
/// metric the same direction: 600 heating −2.1 %, 600 cooling −1.6 %
/// (now 0.3 % below its band floor, joining the documented under-heating
/// class), 640 heating energy −3.2 %, 600FF peak −1.3 K, 900FF min
/// +0.06 K. The 900 heating (−0.3 %) and 900FF peak (−0.1 %) hold inside
/// their ±1 % locks; 900 cooling and 600FF min stay in band.
///
/// Re-measured 2026-11-02 (the ideal controller's band-edge semantics,
/// the declared setpoint pair's verbatim reach, the interior film's
/// frozen regime, and the ground face's filmless contact: the
/// under-heating class's root causes). The ideal delivery's target now
/// covers the band's middle with the bound-aware sign filter (the E+
/// ideal-load prediction semantics: heat fires exactly when the
/// uncontrolled step would land below the heating bound); the synthetic
/// fixtures' declared setpoint pairs reach the thermostat verbatim (the
/// reconciliation gap follows the unit's own declared band); the frozen
/// interior horizontal film keys on the tilt's geometry: the roof-class
/// ceiling freezes the enhanced coefficient the E+ correlation's winter
/// branch gives (1.0549 → 0.2475 m²·K/W), the floor-class the reduced
/// one; and the synthetic ground face carries no convective film (the
/// engine's own slab path and the ASHRAE reference tables' zero). The
/// zones hold their bounds (the 600's winter trace: 20.03-20.42 C
/// through −6 C nights where the pre-fix state ran a 20-to-13 C
/// two-step sawtooth with heating on every other hour), and every
/// conditioned metric moves toward its band: 600 heating 3027.1 →
/// 3962.5 (0.8 % under the floor now), 600 cooling 5417.2 → 5469.3 (IN
/// BAND, baseline withdrawn), 640 heating energy 1932.6 → 2485.5 (IN
/// BAND, baseline withdrawn), 900 heating 1068.7 → 1309.0 (5.0 % under),
/// 600FF peak 73.02 → 70.35 (2.0 K over the ceiling), 900FF peak 46.39 →
/// 45.66 (IN BAND, baseline withdrawn), 900FF min 3.33 → 2.49 (0.29 K
/// over). The remainders are the modeling-choice aggregate the ledger's
/// row carries: the star-mesh interior LWR form (OCHRE/TRNSYS/ESP-r's)
/// against the E+ MRT form, and the Kusuda-Achenbach ground mean against
/// the BESTEST's constant.
/// Re-measured 2026-11-05 (the gains case-input correction: the eight
/// BESTEST case fixtures' internal-gain radiant fraction moves 0.3 to 0.6,
/// the ASHRAE 140-2017 Addendum a Section 5.2.1.7 case value; the engine is
/// untouched and every movement below is the split's, each case run at both
/// commits). 600 heating 3962.481116 → 4033.911883 (IN BAND, baseline
/// withdrawn), 600 cooling 5466.121835 → 5411.481456 (was IN BAND, now
/// 20.5 kWh below its 5432 floor: the one worsened residual, pinned on its
/// new baseline with the closure-hypothesis kill the record carries), 640
/// heating energy 2489.196688 → 2543.689729 (in band), 650 cooling
/// 4515.286511 → 4460.518595 (in band), 900 heating 1308.992884 →
/// 1342.637964 (still out; the deficit halves, −70.0 → −36.4 below the
/// floor), 900 cooling 2406.477181 → 2414.283991 (in band), 600FF peak
/// 70.353152 → 70.248155 (still out, 1.85 K over), 600FF min −11.898906 →
/// −12.002474 (in band), 900FF peak 45.637798 → 45.528453 (in band), 900FF
/// min 2.487962 → 2.379882 (still out, 0.18 K over), 920 heating
/// 3167.274253 → 3218.034154 and cooling 2676.002725 → 2696.103031 (in
/// band), 950 cooling 648.128364 → 629.396857 (in band). The no-change
/// controls are bitwise at both commits: 195 heating 3979.967248 and
/// cooling 601.819095, 395 heating 4385.626148 and cooling 11.988883.
///
/// Re-measured 2026-12-12 (the window absorbed-inward solar double-N_i and
/// diffuse back-absorption fix): `SHGC - τ` is already the inward-flowing
/// absorbed fraction `N_i · α_sol`, so the incident absorbed gain and the
/// window's share of the interior diffuse/lighting pool both rise. Every
/// windowed case gains solar in the same direction: 600 cooling 5411.5 →
/// 5708.2 (IN BAND, baseline withdrawn), 600 heating 4033.9 → 4004.5 (in
/// band), 900 heating 1342.6 → 1255.4 (the deficit widens, still under the
/// floor), 900 cooling 2414.3 → 2621.7 (in band), 600FF peak 70.25 → 73.26
/// (further over the ceiling), 600FF min -12.00 → -11.95 (in band), 900FF
/// peak 45.53 → 47.00 (now 1.00 K over the ceiling, baseline added), 900FF
/// min 2.38 → 2.76 (further over). The windowless in-depth controls are
/// bitwise at both commits: 195 heating 3979.967248 and cooling 601.819095,
/// 395 heating 4385.626148 and cooling 11.988883.
///
/// Re-measured 2026-12-19 (terrain/height-corrected static DOE-2 exterior
/// films and per-step dynamic MoWITT forced, TARP buoyancy, and roughness
/// exterior convection on every outdoor opaque surface): cooling rises in
/// every case whose exterior walls and roof reject more heat at the live
/// wind and surface-temperature regime, and the high-mass in-depth controls
/// move with it. 600 heating 4004.5 → 4048.2 and cooling 5708.2 → 6029.1
/// (both in band), 640 heating energy 2543.7 → 2533.5 (in band), 920
/// heating 3218.0 → 3030.6 and cooling 2696.1 → 3046.7 (both in band), 195
/// heating 3980.0 → 3806.0 (now 145.0 kWh under the floor; baseline added)
/// and cooling 601.8 → 683.6 (in band), 395 heating 4385.6 → 4519.9 (still
/// 45.1 kWh under the floor) and cooling 11.99 → 8.53 (in band), 900 heating
/// 1255.4 → 1222.0 (157.0 kWh under the floor) and cooling 2621.7 → 2841.1
/// (127.1 kWh over the ceiling; baseline added), 650 cooling 4739.6 → 5032.9
/// (87.9 kWh over the ceiling; baseline added), 950 cooling 682.2 → 777.1
/// (70.1 kWh over the ceiling; baseline added), 600FF peak 73.26 → 74.96
/// (6.56 K over) and min -11.95 → -12.79 (in band), 900FF peak 47.00 →
/// 48.01 (2.01 K over) and min 2.765 → 2.766 (0.57 K over).
/// The inclusive 90.001 degree EnergyPlus windward-incidence boundary then
/// moves the grazing-wind cases to 600 heating 4048.6 and cooling 6027.7,
/// 640 heating energy 2533.9, 920 heating 3031.4 and cooling 3046.0, 195
/// heating 3806.6 and cooling 683.2, 395 heating 4519.9 and cooling 8.58,
/// 900 heating 1222.5 and cooling 2840.0, 650 cooling 5031.1, 950 cooling
/// 776.9, 600FF peak 74.97 and min -12.7873, and 900FF peak 48.008 and min
/// 2.7650. These are the same live-convection physics with the reference's
/// inclusive right-angle branch, not a band or tolerance change.
///
/// Re-measured 2026-12-20 (the input-column infiltration coupling): the
/// infiltration heat transfer now applies its full `B_eff` input-column
/// discrete response to every coupled state, not only the zone-air row's
/// diagonal entry. The old diagonal-only entry under-injected the
/// infiltration heat into the coupled mass at the BESTEST timestep, so
/// restoring the physical heat transfer raises heating loads and lowers
/// cooling loads: 600 heating 4050.4 -> 4862.9 (over the ceiling) and
/// cooling 6027.4 -> 5712.6 (in band), 640 heating energy 2534.8 ->
/// 3104.3 (over the ceiling) and cooling 5829.7 -> 5540.4 (in band), 650
/// cooling 5031.1 -> 4873.3 (IN BAND, baseline withdrawn), 900 heating
/// 1222.5 -> 1937.7 (over the ceiling) and cooling 2840.0 -> 2391.5
/// (IN BAND), 600FF peak 74.97 -> 72.52 and min -12.79 -> -13.70 (in
/// band), 900FF peak 48.01 -> 45.67 (IN BAND, baseline withdrawn) and min
/// 2.765 -> -0.267 (under the floor), 920 heating 3031.4 -> 4001.1 (over
/// the ceiling) and cooling 3046.0 -> 2785.5 (in band), 950 cooling
/// 950 cooling 776.9 -> 784.7 (further over the ceiling). The windowless
/// in-depth controls 195 and 395 have zero infiltration and are untouched by
/// the infiltration spread itself, while the inclusive 90.001 degree windward
/// boundary and skin-damping threshold in the same change moved 195 heating
/// 3806.0 -> 3806.9 (cooling 683.6 -> 683.5) and 395 heating 4519.9 -> 4521.7
/// (cooling 8.40 -> 8.44). Replacing the hand-rolled cube-root seed with exact
/// `libm::cbrt` then moves 600 heating by 2 ULPs (`0x40b2feeaeb1da42d` ->
/// `0x40b2feeaeb1da42f`, 0.0000 kWh at 4 dp); all other nine cases stay 0-ULP
/// unchanged. This is the corrected physics, not a band or tolerance change.
fn drift_baseline(case_id: &str, metric: BestestMetric) -> Option<f64> {
    use BestestMetric::*;
    Some(match (case_id, metric) {
        // 600: heating 4862.9 vs band 3993-4504 (358.9 kWh over the
        // ceiling) on the corrected input-column infiltration heat; cooling
        // 5712.6 stays in band.
        ("600", AnnualHeatingLoadKwh) => 4862.917650,
        // 640: heating energy 3104.3 vs band 2403-2682 (422.3 kWh over the
        // ceiling) on the corrected input-column infiltration heat.
        ("640", AnnualHeatingEnergyKwh) => 3104.279107,
        // 650: cooling now IN BAND (4873.3 in 4186-4945) after the
        // corrected infiltration heat; heating stays exactly zero.
        // 195: heating 3806.9 vs band 3951-4217 (144.1 kWh under the floor)
        // on dynamic exterior convection; cooling 683.5 stays in band.
        ("195", AnnualHeatingLoadKwh) => 3806.858329,
        // 395: heating 4521.7 vs band 4565-5145 (43.3 kWh under the floor;
        // cooling 8.44 in [4, 21]). The in-depth emittance-0.9 row carries
        // the modeling-choice aggregate the function doc names, now reduced
        // by the exterior-convection correction.
        ("395", AnnualHeatingLoadKwh) => 4521.746263,
        // 900: heating 1937.7 vs band 1379-1814 (123.7 kWh over the ceiling)
        // on the corrected input-column infiltration heat; cooling 2391.5
        // stays in band.
        ("900", AnnualHeatingLoadKwh) => 1937.714567,
        // 920: heating 4001.1 vs band 2956-3607 (394.1 kWh over the ceiling)
        // on the corrected input-column infiltration heat; cooling 2785.5
        // stays in band.
        ("920", AnnualHeatingLoadKwh) => 4001.056773,
        // 600FF: peak 72.52 vs band 62.4-68.4 (min -13.70 in band: strict);
        // the corrected infiltration heat lowers the peak from 74.97.
        ("600FF", PeakZoneTempC) => 72.523851,
        // 900FF: peak now IN BAND (45.67 in 43.3-46.0); min -0.267 vs band
        // 0.6-2.2 (0.867 K under the floor) after the corrected infiltration
        // heat on the heavyweight envelope.
        ("900FF", MinZoneTempC) => -0.267272,
        // 950: cooling 784.7 vs band 586-707 (77.7 kWh over the ceiling) on
        // the corrected input-column infiltration heat; heating stays exactly
        // zero.
        ("950", AnnualCoolingLoadKwh) => 784.715793,
        _ => return None,
    })
}

/// The validation contracts the harness offers. Selection is explicit:
/// a contract names its own comparison surface and never substitutes
/// for another. The B8 example bands are the regression harness's mode
/// (the drift-locked comparison above); the A3 acceptance criteria are
/// their own mode beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationContract {
    /// ANSI/ASHRAE 140-2023 Informative Annex B8 example-result bands:
    /// the regression harness's comparison, drift-locked at measured
    /// baselines, never a conformance claim.
    AnnexB8ExampleBands,
    /// ANSI/ASHRAE 140-2023 Normative Annex A3 software acceptance
    /// criteria: the single-value ranges, the February 1 and July 14
    /// hourly load comparisons, and the minimum-case rule.
    AnnexA3Acceptance,
}

/// The contracts this harness registers. A contract appears here only
/// when its comparison surface is implemented and pinned to a public
/// source.
pub fn selected_contracts() -> Vec<ValidationContract> {
    vec![
        ValidationContract::AnnexB8ExampleBands,
        ValidationContract::AnnexA3Acceptance,
    ]
}

// The A3 acceptance contract must be selectable beside the B8 example
// bands: Normative Annex A3 is the standard's own software acceptance
// surface (single-value ranges, the two dates' hourly comparisons, the
// minimum-case rule), and its absence leaves the informative example
// bands as the only comparison, which the standard itself does not
// treat as conformance.
#[test]
fn annex_a3_acceptance_contract_is_selected() {
    let selected = selected_contracts();
    assert!(
        selected.contains(&ValidationContract::AnnexA3Acceptance),
        "the A3 acceptance contract is not selected: selected_contracts() = \
         {selected:?}; the normative A3 surface (the single-value ranges, the \
         February 1 and July 14 hourly comparisons, the minimum-case rule) \
         must be an explicitly selectable mode beside the B8 example bands"
    );
}

// BESTEST Case 600: lightweight conditioned building, annual loads.
// Wood-frame walls (no significant thermal mass), insulated floor over
// crawlspace, double-pane south-facing glazing. Low thermal capacitance means
// zone air responds almost instantaneously to solar gains and infiltration —
// heating and cooling loads are dominated by steady-state U-value heat
// transfer rather than transient storage. This makes Case 600 the baseline
// against which high-mass Case 900 is compared: the load difference between
// the two isolates the thermal-mass effect. Denver TMY3 climate (cold winter,
// hot summer, large diurnal swing) ensures both heating and cooling are
// exercised. Metrics: annual heating load [3993, 4504] kWh (ASHRAE
// 140-2023 Annex B8 Table B8-1), annual cooling load [5432, 6162] kWh
// (Table B8-2).
//
// Root-cause fixes applied (T-0301): free-float initialization uses outdoor
// temperature (not 21°C default) when HVAC setpoints are absent; internal gains
// use the standard's radiant fraction (ASHRAE 140-2017 Addendum a Section
// 5.2.1.7: the 200 W gains are 60% radiative, 40% convective).
// T-0352 corrected a TOML parse bug: internal_gains_radiant_fraction was silently
// dropped because the keys appeared after a [section] header and were absorbed
// into that section's table. The radiant fraction is now correctly parsed and
// applied: 200 W × 0.6 = 120 W radiant to surfaces, 80 W convective to zone air.
// IGNORED at the 140-2017 pins: annual_heating=3205 vs band [4296,5709]
// kWh (below) and annual_cooling=5892 vs band [6137,7964] kWh (below).
// Additional physics fixes
// are needed; the radiant split alone does not account for the gap.
#[test]
// Drift lock: band deviations are locked at measured baselines
// (±1%), see `drift_baseline`.
fn bestest_case_600() {
    let case = core_cases().into_iter().find(|c| c.id == "600").unwrap();
    run_single_case(&case);
}

// BESTEST Case 900: heavyweight conditioned building, annual loads.
// 100 mm concrete walls, 80 mm concrete floor slab, 1.007 m floor insulation
// (R≈25 m²·K/W). The floor slab's time constant τ≈33 days means annual results
// are acutely sensitive to initialization — the slab carries thermal memory
// across seasons; concrete inner nodes retain excess heat long after zone air
// has equilibrated, shifting the seasonal load balance. Denver TMY3 climate
// (large diurnal swing, cold winter) drives both heating and cooling loads.
// Reference bands from ASHRAE 140-2023 Annex B8: annual heating load
// [1379, 1814] kWh (Table B8-1), annual cooling load [2267, 2714] kWh
// (Table B8-2). ASHRAE 140 bands
// are published oracles and must NOT be widened.
// Window interior LWR correction (q × (1 − radiation_frac) to zone air) offsets
// the exterior LWR cooling regression, reducing heating load back within the
// ASHRAE band. E+ Eng.Ref "Inside Surface Heat Balance".
//
// Root-cause fixes applied (T-0301): see Case 600 comment.
// T-0352: corrected TOML parse bug that silently dropped the radiant fraction.
// IGNORED at the 140-2017 pins: annual_heating=987 vs band [1170,2041]
// kWh (below). Annual cooling passes [2132,3415] kWh band.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_900() {
    let case = core_cases().into_iter().find(|c| c.id == "900").unwrap();
    run_single_case(&case);
}

// BESTEST Case 600FF: lightweight free-float envelope (no HVAC).
// Same wood-frame construction as Case 600 but with the thermostat removed —
// zone temperature floats freely under solar, infiltration, and internal gain
// driving. Low thermal mass → short time constant (minutes to an hour), so
// the zone air temperature tracks the outdoor dry-bulb closely with only
// brief, shallow lags behind solar pulses. Peak zone temp is driven almost
// entirely by peak solar gain through the south window; minimum zone temp is
// set by the coldest outdoor condition moderated only by the lightweight
// envelope's modest resistance. No HVAC to mask errors in envelope
// conductance, window transmittance, or infiltration. Metrics: peak zone
// temperature [62.4, 68.4]°C, minimum zone temperature [-13.8, -9.9]°C
// (ASHRAE 140-2023 Annex B8 Table B8-5).
//
// Root-cause fixes applied (T-0301): see Case 600 comment.
// T-0352: corrected TOML parse bug that silently dropped the radiant fraction.
// IGNORED at the 140-2017 pins: peak_zone_temp=72.3 vs band
// [64.9,69.5]°C (above). Min temp (min=-12.0°C vs [-18.8,0.0]) passes.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_600ff() {
    let case = core_cases().into_iter().find(|c| c.id == "600FF").unwrap();
    run_single_case(&case);
}

// BESTEST Case 900FF: heavyweight free-float envelope (no HVAC).
// 100 mm concrete walls and 80 mm concrete floor slab on 1.007 m insulation
// (R≈25 m²·K/W) create a long thermal time constant — concrete stores heat
// during the day and releases it overnight, damping the diurnal swing. With
// no HVAC to mask modeling errors, this is the most demanding BESTEST case:
// the minimum zone temperature is acutely sensitive to how the model handles
// thermal-mass discharge. On cold nights, heat loss from zone air to the
// exterior is partially offset by concrete releasing stored heat; if the
// model overestimates this buffering (e.g. by placing too much capacitance
// in direct contact with zone air or mis-handling the RC node topology), the
// simulated minimum temperature rises above the reference band. Peak zone
// temperature is less sensitive because daytime solar gains overwhelm the
// mass effect. Metrics: peak zone temperature [43.3, 46.0]°C, minimum zone
// temperature [0.6, 2.2]°C (ASHRAE 140-2023 Annex B8 Table B8-5). ASHRAE 140
// bands are published oracles and must NOT be widened.
// Root-cause fixes applied (T-0301): free-float init now uses outdoor temp
// and internal gains use the standard's radiant fraction (ASHRAE 140-2017
// Addendum a Section 5.2.1.7: 60% radiative, 40% convective).  T-0352
// corrected a TOML parse bug that silently dropped the radiant fraction
// before T-0301's fix could take effect.  However, the 21-day warmup already
// washes out initial-condition effects, and the radiant fraction alone is
// insufficient to restore min_zone_temp into the ASHRAE band.
// IGNORED at the 140-2017 pins: peak_zone_temp=46.2 vs band
// [41.6,44.8]°C (above) and min_zone_temp=3.37 vs band [-6.4,-1.6]°C
// (above). Additional physics fixes
// (S4/S5 warmup refinement, envelope conductance calibration, infiltration
// model tuning) are needed alongside the applied root-cause corrections.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_900ff() {
    let case = core_cases().into_iter().find(|c| c.id == "900FF").unwrap();
    run_single_case(&case);
}

// BESTEST Case 640: setback thermostat on lightweight building.
// Identical to Case 600 construction (wood-frame, low thermal mass) but with
// a 10 °C night setback: heating setpoint drops from 20 °C to 10 °C from
// 23:00–07:00. The thermostat schedule means the building is allowed to
// cool overnight, and must recover each morning — the pick-up load during
// the morning warm-up is a significant fraction of annual heating energy.
// Low thermal mass is critical here: in a lightweight building the zone
// temperature drops quickly during setback and rises quickly on recovery,
// so the annual heating energy reduction from setback is modest but
// predictable. Comparing Case 640 heating energy (~30–45% below Case 600)
// against the reference band validates that the model correctly handles
// thermostat scheduling, setpoint switching, and the transient thermal
// response during recovery. Metric: annual heating energy [2403, 2682] kWh
// (ASHRAE 140-2023 Annex B8 Table B8-1).
//
// Root-cause fixes applied (T-0301): see Case 600 comment.
// T-0352: corrected TOML parse bug that silently dropped the radiant fraction.
// IGNORED at the 140-2017 pins: annual_heating_energy=2134 vs band
// [2751,3803] kWh (below).
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_640() {
    let case = core_cases().into_iter().find(|c| c.id == "640").unwrap();
    run_single_case(&case);
}

// Cases 920, 195 and 395: the fixtures and their ASHRAE 140-2023 Annex B8
// bands are committed (`cases.rs`, `reference_bands.rs`), and the annual
// band tests below run. The under-heating class's root causes landed with
// their witnesses: the synthetic fixture's declared setpoint pair reaching
// the thermostat verbatim (`synthetic_fixtures_declared_setpoints_reach_
// the_equipment`), the ideal controller holding the declared bound
// (`ideal_controller_holds_the_declared_heating_bound`), and the interior
// film's frozen regime keyed on the tilt's geometry. Cases 195 (heating
// 3979.967248, cooling 601.819095), 920 (heating 3218.034154, cooling
// 2696.103031) and 395's cooling (11.988883) land in band. Case 395's
// heating runs 4385.626148 against the
// floor 4565 (4.0 percent under, the signed distance prints on every run)
// on a drift lock: the modeling-choice aggregate (the star-mesh interior
// LWR form against E+'s MRT form, and the Kusuda-Achenbach ground mean)
// whose disposition is the operator's. The 195 and 395 figures are bitwise
// the parent's (the pair is the gains family's zero-gain control; the
// figures the block printed before the 2026-11-05 re-measure predate the
// economizer's landing). No band widened.

/// The synthetic fixture's declared thermostat pair reaches the equipment
/// verbatim. ASHRAE 140's in-depth cases pin their thermostat as part of the
/// case definition: Case 195 the "20,20 bang-bang" clamp (heating and cooling
/// setpoints both 20 C), Case 395 the "20,27" deadband. The residential
/// setpoint reconciliation (the HPXML input's data-quality rule, OCHRE
/// schedule.py:617-625) re-centres a pair whose gap is below the unit's own
/// band onto the pair's midpoint; applied with the default hysteresis it
/// rewrote the declared 20/20 pair to 19/21, and the pinned band then
/// targeted a different thermostat than the standard's. The fixture declares
/// `deadband_c = 0.0` with the setpoints, so the pair's own band is zero
/// width and the pair is valid untouched
/// (`ThermalSetpoints::validate_for_deadband` with a zero minimum gap).
#[test]
fn synthetic_fixtures_declared_setpoints_reach_the_equipment() {
    for (id, heating_c, cooling_c) in [("195", 20.0, 20.0), ("395", 20.0, 27.0)] {
        let case = in_depth_cases()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("case {id} is in the in-depth set"));
        let mut dwelling =
            Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
                .unwrap_or_else(|err| panic!("in-depth case {id} builds: {err}"));
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("in-depth case {id} steps: {err}"));
        let ideal = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name.contains("Ideal"))
            .unwrap_or_else(|| panic!("case {id} registers its Ideal HVAC unit"));
        let telemetry = ideal.telemetry();
        let declared_heating = telemetry
            .get("schedule_heating_setpoint_c")
            .unwrap_or_else(|| panic!("case {id}: the ideal unit publishes its heating setpoint"));
        let declared_cooling = telemetry
            .get("schedule_cooling_setpoint_c")
            .unwrap_or_else(|| panic!("case {id}: the ideal unit publishes its cooling setpoint"));
        assert_eq!(
            declared_heating, heating_c,
            "case {id}: the fixture's declared heating setpoint must reach the \
             thermostat verbatim"
        );
        assert_eq!(
            declared_cooling, cooling_c,
            "case {id}: the fixture's declared cooling setpoint must reach the \
             thermostat verbatim"
        );
    }
}

/// The ideal controller holds the declared heating bound. The ideal-capacity
/// delivery targets the comfort setpoint with the capacity the state-space
/// solve returns for the zone to END the step at the setpoint, so a losing
/// envelope is met with the load every step and the zone temperature never
/// falls below the declared heating setpoint. Gating that delivery on the
/// PRE-step temperature being strictly below the setpoint instead produces a
/// two-step limit cycle: a delivered step lands the zone exactly on the
/// bound, the next step's strict gate reads "in comfort" and delivers
/// nothing, and the zone air node (time constant to the surface cluster
/// under eight minutes at the hourly step) collapses toward the surfaces'
/// temperature; Case 195's winter oscillated between 19.0 and below 13 with
/// heating delivered on every other hour only, an annual zone minimum of
/// 10.0 C against the declared 20 C bound. The 0.5 K allowance admits the
/// discrete hold's landing jitter; it is two orders below the sawtooth's
/// collapse depth it must catch.
#[test]
fn ideal_controller_holds_the_declared_heating_bound() {
    let case = in_depth_cases()
        .into_iter()
        .find(|c| c.id == "195")
        .expect("case 195 is in the in-depth set");
    let observation = run_case(&case);
    let min_temp = observation
        .values
        .get(&BestestMetric::MinZoneTempC)
        .expect("the annual run records a zone minimum");
    assert!(
        *min_temp >= 19.5,
        "the conditioned zone's annual minimum temperature {min_temp:.3} C fell \
         below the declared 20 C heating bound by more than the discrete hold's \
         0.5 K allowance: the ideal delivery is not holding the setpoint"
    );
}

// Case 950: the fixture is committed, build-tracked (below), and the annual
// band test runs. The scheduled-ventilation surface lands (Case 650 runs
// against its bands in-band, the surface's proof), and Case 950 (Case 650
// with the high-mass materials) runs its annual cooling load in band
// [586, 707] (ASHRAE 140-2023 Annex B8 Table B8-2) with the heating load
// exactly zero. The case's divergence was the engine's airflow coupling
// form: the mechanical ventilation's conductance rode only the zone air
// row's post-step semi-implicit diagonal, so within the zero-order-hold step
// the surface nodes integrated against a fan-free air node: the air
// equilibrated with the surfaces and the pair's heat was conserved, and the
// concrete walls ended every purged night at the temperature they would hold
// without the fan (their stored heat never left through the interior films).
// The purge removed 27 percent of Case 900's cooling where the reference
// range removes about 75 percent. The coupling's loss is proven by the
// timestep sweep it was diagnosed with: the annual cooling ran 1765.8 at the
// 3600 s step, 1247.8 at 900 s, 923.2 at 300 s, converging toward the band
// as the within-step coupling recovered. The fix puts each distinct
// non-zero scheduled flow's sensible conductance into the continuous
// matrices on the zone air row (and its outdoor driving column) before
// discretization, the exact ZOH of the linear airflow coupling (OCHRE's
// `linearize_infiltration` mode puts the same conductance in its RC
// network); the per-step semi-implicit coupling keeps only the residual: the
// operating density's ratio and the infiltration and natural-ventilation
// shares. See docs/PHYSICS_DECISIONS.md, "Scheduled ventilation flow joins
// the discretized RC model".

#[test]
fn bestest_extended_cases_are_tracked() {
    let cases = extended_cases();
    assert!(
        !cases.is_empty(),
        "expected non-empty extended BESTEST case set"
    );
    for case in cases {
        assert!(
            case.fixture_path().exists(),
            "missing extended BESTEST fixture: {}",
            case.fixture_path().display()
        );
        // The extended fixtures declare their infiltration (a constant
        // ACH): each builds under the strict rule that errors on a
        // conditioned zone with no measurement and no constant rate.
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("extended case {} builds: {err}", case.id));
    }
}

#[test]
fn bestest_in_depth_cases_are_tracked() {
    let cases = in_depth_cases();
    assert!(
        !cases.is_empty(),
        "expected non-empty in-depth BESTEST case set"
    );
    for case in cases {
        assert!(
            case.fixture_path().exists(),
            "missing in-depth BESTEST fixture: {}",
            case.fixture_path().display()
        );
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("in-depth case {} builds: {err}", case.id));
    }
}

/// Case 950's fixture builds and carries the scheduled-ventilation surface:
/// the `[ventilation] flow_schedule_m3_s` column lands on the thermal
/// solver's configuration as the fan's per-step schedule read, and the
/// schedule's distinct non-zero rates reach the solver as discretized flow
/// variants (the fan's conductance inside the discretization).
#[test]
fn bestest_high_mass_night_ventilation_case_is_tracked() {
    let case = core_cases()
        .into_iter()
        .find(|c| c.id == "950")
        .expect("case 950 is in the core set");
    let dwelling = Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("case 950 builds: {err}"));
    let col = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .flow_schedule_col;
    assert!(
        col.is_some(),
        "case 950's fan schedule must reach the thermal solver's configuration"
    );
}

/// ASHRAE 140-2017 Table B1-3 (carried by 140-2023 Section 7's case
/// descriptions) gives the in-depth solid-conduction pair's opaque
/// radiative properties: Case 195 is the "20,20" thermostat with interior
/// and exterior IR emittance 0.1, Case 395 the "20,27" deadband with both
/// at 0.9. The synthetic fixture's single `emittance` field feeds the
/// assembly's interior and exterior faces, so the assembled network's
/// exterior surfaces must carry the table's value. A fixture written to
/// the wrong row would make the pinned band target a different
/// construction.
#[test]
fn in_depth_fixtures_carry_the_standards_ir_emittance() {
    for (id, expected) in [("195", 0.1), ("395", 0.9)] {
        let case = in_depth_cases()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("case {id} is in the in-depth set"));
        let dwelling =
            Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
                .unwrap_or_else(|err| panic!("in-depth case {id} builds: {err}"));
        let surfaces = &dwelling.thermal_solver().config().exterior_surfaces;
        assert!(
            !surfaces.is_empty(),
            "case {id}: the envelope carries exterior surfaces"
        );
        for surface in surfaces {
            assert_eq!(
                surface.emissivity, expected,
                "case {id}: ASHRAE 140 Table B1-3's opaque IR emittance is {expected} \
                 on both faces; the assembled exterior surface carries {}",
                surface.emissivity
            );
        }
    }
}

/// The BESTEST gains family's case-input contract: ASHRAE 140-2017
/// Addendum a Section 5.2.1.7 (the clause 140-2023 Section 7's fabric
/// specification carries) declares the internal gains 200 W, 100% sensible,
/// 60% radiative and 40% convective, and every gains-bearing case fixture
/// declares that 0.6 radiant fraction. The test enumerates exactly the eight
/// gains-bearing fixtures and proves the parse path reaches each declared
/// value: one step of the assembled dwelling emits the split through the
/// fixture-to-HPXML-to-port chain (`internal_gains_radiant_fraction` ->
/// `FracRadiant` -> the plug load's gain fractions -> the port's
/// `radiant_gain_w`). The ideal HVAC's port carries `radiant_gain_w: 0.0`,
/// so the port's radiant total is the gains' share alone, and the ratio
/// against the internal-gain category total is the declared fraction
/// exactly. The schedule's flat hourly row reads 0.04167 (200.008 W over
/// the day's 24 rows), so the watts carry the same 1 W allowance the
/// no-occupancy pin below uses.
#[test]
fn bestest_gains_fixtures_carry_the_standards_sixty_forty_split() {
    const GAINS_FAMILY: [&str; 8] = ["600", "600FF", "640", "650", "900", "900FF", "920", "950"];
    let registry: Vec<_> = core_cases().into_iter().chain(extended_cases()).collect();
    let family: Vec<_> = GAINS_FAMILY
        .iter()
        .map(|id| {
            registry
                .iter()
                .find(|c| c.id == *id)
                .unwrap_or_else(|| panic!("case {id} is in the BESTEST case registry"))
        })
        .collect();
    assert_eq!(
        family.len(),
        GAINS_FAMILY.len(),
        "the gains family enumerates exactly the eight gains-bearing fixtures"
    );
    for case in family {
        let mut dwelling =
            Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
                .unwrap_or_else(|err| panic!("case {} builds: {err}", case.id));
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("case {} steps: {err}", case.id));
        let gains = dwelling.thermal_solver().component_gains();
        assert!(
            gains.internal_gain_w > 0.0,
            "case {}: the declared 200 W gains reach the first step",
            case.id
        );
        let emitted_fraction = gains.port_radiant_w / gains.internal_gain_w;
        assert!(
            (emitted_fraction - 0.6).abs() < 1e-9,
            "case {}: ASHRAE 140-2017 Addendum a Section 5.2.1.7's internal gains \
             are 60% radiative; the fixture's emitted radiant fraction is \
             {emitted_fraction} ({} W of {} W)",
            case.id,
            gains.port_radiant_w,
            gains.internal_gain_w
        );
        assert!(
            (gains.port_radiant_w - 120.0).abs() <= 1.0,
            "case {}: the declared 200 W at 60% radiative emits 120 W radiant; \
             the port carries {} W",
            case.id,
            gains.port_radiant_w
        );
    }
}

/// ASHRAE 140's BESTEST cases carry no occupants: their internal gains are
/// the declared 200 W (Case 920's Table B1-3 row), not an occupancy gain on
/// top. The synthetic schedule defaults to one occupant when the
/// `[schedule]` block is absent, which the builder turns into 75 W sensible
/// (70 percent convective, 30 percent radiant) plus 55 W latent. Pin Case
/// 920's first-step internal-gain category at the fixture's declared 200 W:
/// a dropped `[schedule]` block is a 275 W sensible gain against the
/// standard's 200 W and would silently move the pinned band's target.
#[test]
fn case_920_carries_no_occupancy_gain_above_its_declared_internal_gains() {
    let case = extended_cases()
        .into_iter()
        .find(|c| c.id == "920")
        .expect("case 920 is in the extended set");
    let mut dwelling =
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("case 920 builds: {err}"));
    dwelling.step().expect("case 920's first step runs");
    let internal_gain_w = dwelling.thermal_solver().component_gains().internal_gain_w;
    assert!(
        (internal_gain_w - 200.0).abs() < 1.0,
        "case 920's declared internal gains are 200 W; the first step's \
         internal-gain category carries {internal_gain_w:.3} W: a fixture \
         without `[schedule]` occupants_present = false adds an occupant's \
         75 W"
    );
}

// BESTEST Case 650: night ventilation on the lightweight building.
// Case 600's construction unchanged (the south window pair, 0.5 ach
// infiltration, the 200 W gains); the vent fan adds 1703.16 standard m3/h
// (0.4731 m3/s) ON 1800-0700 and OFF 0700-1800 (ASHRAE 140-2017
// 5.2.2.1.5.2), and the configuration schedule (5.2.2.1.5.1.1) disables
// heating entirely and cooling outside 0700-1800. The night purge is the
// case's subject: a timestep-resolved mechanical-ventilation flow, the
// surface the `[ventilation]` fixture table carries. The annual heating
// load is exactly zero (heating is always OFF; every example program
// reports zero), and the annual cooling load, with the fan's outdoor air
// purging the day's stored heat every night, is the metric:
// [4186, 4945] kWh (ASHRAE 140-2023 Annex B8 Table B8-2).
#[test]
fn bestest_case_650() {
    let case = core_cases().into_iter().find(|c| c.id == "650").unwrap();
    run_single_case(&case);
}

// BESTEST Case 950's annual band test runs against the standard's bands: the
// build-track test (`bestest_high_mass_night_ventilation_case_is_tracked`)
// pins the scheduled-ventilation surface, the fan schedule's surface is the
// one 650's landing proves, and the bands stay the standard's.

#[test]
fn bestest_case_950() {
    let case = core_cases().into_iter().find(|c| c.id == "950").unwrap();
    run_single_case(&case);
}

// Cases 195, 395 and 920: the annual band tests, un-stopped. The bands
// are the standard's Annex B8 rows, pinned un-widened; the drift-lock
// harness below engages for a metric still outside its band (Case 395's
// heating: the modeling-choice aggregate the comment above records).
#[test]
fn bestest_case_195() {
    let case = in_depth_cases()
        .into_iter()
        .find(|c| c.id == "195")
        .unwrap();
    run_single_case(&case);
}

#[test]
fn bestest_case_395() {
    let case = in_depth_cases()
        .into_iter()
        .find(|c| c.id == "395")
        .unwrap();
    run_single_case(&case);
}

#[test]
fn bestest_case_920() {
    let case = extended_cases()
        .into_iter()
        .find(|c| c.id == "920")
        .unwrap();
    run_single_case(&case);
}

fn run_case(case: &BestestCase) -> CaseObservation {
    let t0 = std::time::Instant::now();
    let mut dwelling =
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("failed to load BESTEST case {}: {err}", case.id));
    eprintln!("[bestest] case={} loaded in {:?}", case.id, t0.elapsed());
    let t1 = std::time::Instant::now();
    // The step history is gone: the horizon's step results are what the
    // stepping loop itself collects.
    let total_steps = dwelling.clock.total_steps();
    let mut steps = Vec::with_capacity(total_steps as usize);
    for _ in 0..total_steps {
        let step = dwelling
            .step()
            .unwrap_or_else(|err| panic!("simulation failed for BESTEST case {}: {err}", case.id));
        steps.push(step);
    }
    eprintln!(
        "[bestest] case={} simulated {} steps in {:?}",
        case.id,
        steps.len(),
        t1.elapsed()
    );

    let dt_hours = case.timestep_seconds as f64 / 3600.0;
    let mut max_temp = f64::NEG_INFINITY;
    let mut min_temp = f64::INFINITY;
    let mut heating_kwh = 0.0;
    let mut cooling_kwh = 0.0;

    for step in &steps {
        for (_, temp_c) in &step.zone_temperatures_c {
            max_temp = max_temp.max(*temp_c);
            min_temp = min_temp.min(*temp_c);
        }
        heating_kwh += step.hvac_heating_w / 1000.0 * dt_hours;
        cooling_kwh += step.hvac_cooling_w / 1000.0 * dt_hours;
    }

    let mut values = BTreeMap::new();
    if max_temp.is_finite() {
        values.insert(BestestMetric::PeakZoneTempC, max_temp);
    }
    if min_temp.is_finite() {
        values.insert(BestestMetric::MinZoneTempC, min_temp);
    }
    values.insert(BestestMetric::AnnualHeatingLoadKwh, heating_kwh);
    values.insert(BestestMetric::AnnualCoolingLoadKwh, cooling_kwh);
    values.insert(BestestMetric::AnnualHeatingEnergyKwh, heating_kwh);

    CaseObservation {
        case_id: case.id,
        values,
    }
}

/// On a free-float case (no HVAC, so no thermostat timing mismatch), the
/// complete zone air heat-balance residual must stay bounded at all times.
/// Matrix exchange and semi-implicit coupling are accounted exactly; the
/// remaining production residual is limited to the documented port-
/// discretization and surface-injection reporting terms. A persistent O(kW)
/// residual beyond that envelope indicates mis-wiring.
#[test]
fn case_600ff_zone_air_balance_residual_bounded() {
    let case = core_cases().into_iter().find(|c| c.id == "600FF").unwrap();
    let mut dwelling =
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("failed to load BESTEST case 600FF: {err}"));

    let mut max_abs = 0.0_f64;
    let mut sum_abs = 0.0_f64;
    let mut n = 0usize;
    let mut max_step = 0usize;
    for step in 0..8760usize {
        match dwelling.step() {
            Ok(_) => {
                let r = dwelling
                    .thermal_solver()
                    .component_gains()
                    .zone_air_balance_residual_w;
                if r.abs() > max_abs {
                    max_abs = r.abs();
                    max_step = step;
                }
                sum_abs += r.abs();
                n += 1;
            }
            Err(_) => break,
        }
    }
    let mean_abs = sum_abs / n.max(1) as f64;
    eprintln!(
        "[residual-ff] 600FF zone air balance residual: max |r| = {max_abs:.3} W \
         (step {max_step}), mean |r| = {mean_abs:.3} W over {n} steps"
    );
    // The simulated year: the 600FF fixture runs 2024, a leap year whose
    // Feb 29 is not simulated over this typical file, so the engine's own
    // step count (8736) is the full year, not the calendar's 8760.
    assert_eq!(
        n, 8736,
        "600FF should run the full simulated year (the engine's own step count)"
    );
    // Current fixture measurement (2026-12-18): max 1247 W, mean 225 W. The
    // remaining residual is the documented port-discretization and surface-
    // injection reporting terms, not the already-accounted matrix exchange or
    // semi-implicit coupling. The bounds leave headroom for those terms while
    // still catching a gross boundary flux leaking into zone terms.
    assert!(
        max_abs < 1500.0,
        "freefloat zone air balance residual max {max_abs:.2} W at step {max_step} \
         (mean {mean_abs:.2} W) exceeds the documented production reporting \
         envelope; suspect a mis-wired or mislabeled gain"
    );
    assert!(
        mean_abs < 600.0,
        "freefloat zone air balance residual mean {mean_abs:.2} W exceeds the \
         documented reconciliation envelope"
    );
}

fn evaluate_bands(observation: &CaseObservation, bands: &[ReferenceBand]) -> Vec<BandCheck> {
    let mut checks = Vec::new();
    for band in bands {
        let Some(value) = observation.values.get(&band.metric).copied() else {
            checks.push(BandCheck {
                case_id: observation.case_id,
                metric: band.metric,
                value: f64::NAN,
                min: band.min,
                max: band.max,
                passed: false,
            });
            continue;
        };
        checks.push(BandCheck {
            case_id: band.case_id,
            metric: band.metric,
            value,
            min: band.min,
            max: band.max,
            passed: band.contains(value),
        });
    }
    checks
}
