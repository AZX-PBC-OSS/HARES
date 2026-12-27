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
            // baseline (±1%): a drift-LOCK, not a conformance claim. Any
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
/// the ten active BESTEST cases, pinned to its exact `f64::to_bits()` value in
/// the current production operator (combined live exterior convection,
/// dynamic-duct, full-column Woodbury coupling, dual-bound ideal HVAC comfort
/// control, pre-thermal non-HVAC port refresh, and the South-wall/terrain
/// fixture corrections). Cases 195 and 395 carry no active column coupling, so
/// they are structural zero-column-coupling controls; both were re-measured
/// with the combined operator. The airflow-bearing cases are re-measured
/// whenever a deliberate physics change moves them. Re-measure a pin only with
/// a measured cause. Retaining the legacy pipeline's thermal-stage late delta
/// in the pre-thermal refresh moved Case 600 heating and Case 900 heating by
/// one ULP and Case 900 minimum zone temperature by one ULP; the other active
/// pins are bitwise unchanged. The net-area material layers and live outdoor
/// window exterior film re-measured every windowed case; windowless controls
/// 195 and 395 stay bitwise unchanged. The corrected lightweight timber floor
/// (650 kg/m3, 1200 J/(kg K)) re-measured all six lightweight cases; the four
/// heavyweight cases remain bitwise unchanged. The certified live-window skin
/// Newton solve and scalar `m = 1` Woodbury path re-measured Case 640 heating,
/// Case 900 heating/cooling, and Case 900FF minimum zone temperature by 1-3
/// ULP; every other active pin, including 195 and 395, remains bitwise
/// unchanged.
///
/// Re-measured 2026-12-27 after Cases 650 and 950 declare
/// `combination = "additive"` (ASHRAE 140 Section 7.2.2.1.5: the 0.4731 m3/s
/// night-purge fan adds to the 0.0180 m3/s infiltration instead of combining
/// in quadrature). The two night-ventilation cases' peak, minimum and cooling
/// pins move: Case 650 cooling 4735.474639 kWh, peak 35.399801 C, min
/// -15.515230 C; Case 950 cooling 817.855141 kWh, peak 33.824116 C, min
/// -12.872010 C. Both heating loads stay zero and every other case is bitwise
/// unchanged.
fn zero_ulp_pin(case_id: &str, metric: BestestMetric) -> Option<u64> {
    use BestestMetric::*;
    Some(match (case_id, metric) {
        // Case 600
        ("600", AnnualHeatingLoadKwh) => 0x40b1b4ba46c96c1c,
        ("600", AnnualCoolingLoadKwh) => 0x40b6fad8d56a3903,
        ("600", AnnualHeatingEnergyKwh) => 0x40b1b4ba46c96c1c,
        ("600", PeakZoneTempC) => 0x403b000000000006,
        ("600", MinZoneTempC) => 0x4033fffffffffffd,
        // Case 900
        ("900", AnnualHeatingLoadKwh) => 0x409d1be724d1068e,
        ("900", AnnualCoolingLoadKwh) => 0x40a408afe5232eee,
        ("900", AnnualHeatingEnergyKwh) => 0x409d1be724d1068e,
        ("900", PeakZoneTempC) => 0x403b000000000004,
        ("900", MinZoneTempC) => 0x4033fffffffffffd,
        // Case 600FF
        ("600FF", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("600FF", AnnualCoolingLoadKwh) => 0x0000000000000000,
        ("600FF", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("600FF", PeakZoneTempC) => 0x405080d29bfc5209,
        ("600FF", MinZoneTempC) => 0xc029a6a295ba5435,
        // Case 900FF
        ("900FF", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("900FF", AnnualCoolingLoadKwh) => 0x0000000000000000,
        ("900FF", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("900FF", PeakZoneTempC) => 0x40465d3e942dc31d,
        ("900FF", MinZoneTempC) => 0x3fe76ed1e3ed0b31,
        // Case 640
        ("640", AnnualHeatingLoadKwh) => 0x40a5ccfcd91dc0b9,
        ("640", AnnualCoolingLoadKwh) => 0x40b5fb78db5ffacc,
        ("640", AnnualHeatingEnergyKwh) => 0x40a5ccfcd91dc0b9,
        ("640", PeakZoneTempC) => 0x403b000000000007,
        ("640", MinZoneTempC) => 0x4023fffffffffffd,
        // Case 650
        ("650", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("650", AnnualCoolingLoadKwh) => 0x40b27f7981e9283d,
        ("650", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("650", PeakZoneTempC) => 0x4041b32cab5a248f,
        ("650", MinZoneTempC) => 0xc02f07cc474c137c,
        // Case 950
        ("950", AnnualHeatingLoadKwh) => 0x0000000000000000,
        ("950", AnnualCoolingLoadKwh) => 0x40898ed754688f58,
        ("950", AnnualHeatingEnergyKwh) => 0x0000000000000000,
        ("950", PeakZoneTempC) => 0x4040e97c9fbf23fd,
        ("950", MinZoneTempC) => 0xc029be78196b307d,

        // Case 195
        ("195", AnnualHeatingLoadKwh) => 0x40b1011ae35fe37b,
        ("195", AnnualCoolingLoadKwh) => 0x4085de2ece449011,
        ("195", AnnualHeatingEnergyKwh) => 0x40b1011ae35fe37b,
        ("195", PeakZoneTempC) => 0x4034000000000003,
        ("195", MinZoneTempC) => 0x4033fffffffffffd,
        // Case 395
        ("395", AnnualHeatingLoadKwh) => 0x40b336a0565f8b2b,
        ("395", AnnualCoolingLoadKwh) => 0x4024e32bed88be4b,
        ("395", AnnualHeatingEnergyKwh) => 0x40b336a0565f8b2b,
        ("395", PeakZoneTempC) => 0x403b000000000003,
        ("395", MinZoneTempC) => 0x4033fffffffffffd,
        // Case 920
        ("920", AnnualHeatingLoadKwh) => 0x40ac334c30f1f383,
        ("920", AnnualCoolingLoadKwh) => 0x40a70a9c610eb6b5,
        ("920", AnnualHeatingEnergyKwh) => 0x40ac334c30f1f383,
        ("920", PeakZoneTempC) => 0x403b000000000005,
        ("920", MinZoneTempC) => 0x4033fffffffffffc,
        _ => return None,
    })
}

/// Drift-lock baselines, measured 2026-09-11
/// (after the metrics rework and exact parallel rad_res). Every out-of-band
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
/// cooling 601.819095, 395 heating 4385.568651 and cooling 11.081156.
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
/// 395 heating 4385.568651 and cooling 11.081156.
/// Re-measured 2026-12-19 (full-column Woodbury coupling on infiltration and
/// rad_frac == 0 exterior LWR): the direct-column correction restores the
/// within-step mass response to airflow, raising heating loads and lowering
/// cooling loads and free-float peaks. The annual sweeps quoted at that
/// change were pre-netting and are superseded by the 2026-12-20 re-measure
/// below. The zero-column in-depth
/// controls 195 and 395 are bitwise unchanged. Case 600 heating 4004.54 -> 4796.92 (over
/// the ceiling), cooling 5708.17 -> 5376.50 (under the floor); 640 heating
/// 2515.43 -> 3065.45 (over the ceiling); 900 heating 1255.41 -> 1974.31
/// (still out, now above the ceiling), cooling 2621.72 -> 2192.79 (under the
/// floor); 600FF peak 73.26 -> 70.27 (still over, improved), min -11.95 ->
/// -12.79 (in band); 900FF peak 47.00 -> 44.74 (in band, baseline withdrawn),
/// min 2.76 -> -0.15 (under the floor); 920 heating 3129.50 -> 4104.69 (over
/// the ceiling); 650 cooling 4739.64 -> 4536.83 and 950 cooling 682.21 ->
/// 685.11 (both in band). The remaining out-of-band rows are pinned at their
/// measured baselines; no band widened.
/// Re-measured 2026-12-20 (the ideal-capacity solve nets the prepare
/// build's full non-HVAC port input vector, including radiant and shortwave
/// surface contributions, plus the full-column late-arrival delta estimated
/// by the last integrate, alongside the current step's non-port environmental
/// injection, and the ideal controller's inclusive cooling bound carries a
/// 1e-9 C round-off slack): the conditioned rows move with the corrected
/// delivery and bound. Case 600 heating 4799.57 -> 4731.26, cooling 5896.65
/// -> 5941.88; 640 heating energy 3030.18 -> 2977.37, cooling 5708.90 ->
/// 5756.88; 650 cooling 5018.40 -> 5067.89; 900 heating 1969.53 -> 1949.73,
/// cooling 2497.96 -> 2521.84; 920 heating 4035.94 -> 4008.20, cooling
/// 2768.23 -> 2787.25; 950 cooling 843.25 -> 856.82; 395 heating 4385.57 ->
/// 4385.63, cooling 11.08 -> 12.60. Case 600, 640, 900, and 920 cooling sit
/// inside their bands and retire their baselines; Case 600/640/900/920
/// heating, 650/950 cooling, and 395 heating remain out of band on their
/// refreshed baselines. The free-float cases 600FF and 900FF and the in-depth
/// control 195 are bitwise unchanged. Annual 3600/900/300 s sweeps over the
/// committed `600.toml` and `900.toml` fixtures (`duration = 31536000`, start
/// `2024-01-01T00:00:00-07:00`) measure Case 600 heating
/// 4731.26/4719.54/4726.87 kWh and cooling 5941.88/6044.99/6073.13 kWh, and
/// Case 900 heating 1949.73/1928.64/1926.12 kWh and cooling
/// 2521.84/2542.61/2553.32 kWh under this netting; all sit within 3 percent
/// of the 300 s limit. Reproduce them with `cargo test --release -p
/// hares-core --test bestest
/// timestep_sweep::annual_bestest_energy_and_peak_temperature_converge_over_the_sweep
/// -- --exact --ignored --nocapture`; the annual check is ignored by default,
/// while the routine regression suite runs 14-day windows.
///
/// Re-measured 2026-12-21 on the combined live exterior convection,
/// dynamic-duct, and full-column Woodbury physics: the committed 14-day
/// fixture drift is `+0.1324` percent winter heating and `+0.8718` percent
/// summer cooling, and the current BESTEST pins are Case 600 heating
/// `4765.88` / cooling `6271.22` kWh, Case 640 heating energy `2994.21` kWh,
/// Case 650 cooling `5352.44` kWh, Case 900 heating `1905.05` / cooling
/// `2744.87` kWh, Case 920 heating `3896.28` / cooling `2985.79` kWh, Case
/// 950 cooling `958.58` kWh, Case 195 heating `3800.19` / cooling `692.36`
/// kWh, Case 395 heating `4515.75` / cooling `9.18` kWh, Case 600FF peak
/// `71.67` C / minimum `-13.58` C, and Case 900FF peak `45.71` C / minimum
/// `-0.19` C. No band widened.
///
/// Re-measured 2026-12-22 on the combined tree after restoring the gross
/// 21.6 m2 `south-wall` (9.6 m2 net opaque south wall on the seven
/// south-glazed cases) and flat-open `site_type = "rural"` terrain on all ten
/// active fixtures, the dual-bound ideal HVAC comfort-band solve, and the
/// pre-thermal non-HVAC port refresh. The re-measured rows are: 600 heating
/// 5410.42 (above the 4504 ceiling,
/// cooling 6064.25 now IN BAND and its baseline withdrawn), 640 heating
/// energy 3460.41 (above the 2682 ceiling), 650 cooling 5134.54 (above the
/// 4945 ceiling), 195 heating 4359.94 (above the 4217 ceiling, cooling
/// 706.59 in band), 395 heating 4935.94 (IN BAND, baseline withdrawn;
/// cooling 15.76 in band), 900 heating 2349.66 (above the 1814 ceiling,
/// cooling 2332.23 IN BAND and its baseline withdrawn), 920 heating 4236.72
/// (above the 3607 ceiling, cooling 2843.15 in band), 950 cooling 756.98
/// (above the 707 ceiling), 600FF peak 67.15 and min -13.56 (both IN BAND,
/// baseline withdrawn), 900FF peak 43.10 (below the 43.3 floor, baseline
/// added) and min -0.12 (below the 0.6 floor). With the net-area material
/// layers and live outdoor window exterior film the 2026-12-23 re-measure
/// puts 900FF peak and minimum in band and leaves nine out-of-band rows:
/// 600 heating 4809.96 and cooling 6251.35, 640 heating energy 3035.53, 650
/// cooling 5309.00, 195 heating 4359.94, 900 heating 1862.98, 920 heating
/// 3609.65, 950 cooling 821.39, and 600FF peak 70.73; no band widened.
///
/// Re-measured 2026-12-24 after correcting the six lightweight BESTEST
/// fixtures' 25 mm timber floor layer to 650 kg/m3 and 1200 J/(kg K)
/// (ASHRAE 140 Table 5-2 / 7-1 and NREL BESTEST-GSR). Case 600 cooling
/// 5882.85 and Case 650 cooling 4732.57 move INTO band and retire their
/// baselines; Case 600FF peak 66.01 moves into band and minimum -12.83
/// stays inside.
/// The six remaining out-of-band rows are 600 heating 4532.73, 640 heating
/// energy 2790.49, 195 heating 4353.11, 900 heating 1862.98, 920 heating
/// 3609.65, and 950 cooling 821.39; the first three re-base below, and the
/// three heavyweight rows stay bitwise unchanged. No band widened.

/// Re-measured 2026-12-27 after Cases 650 and 950 declare additive scheduled
/// ventilation: Case 950's cooling load moves 821.39 -> 817.86 and re-bases
/// below (still above the 707 ceiling); Case 650 stays inside its band at
/// 4735.47.
fn drift_baseline(case_id: &str, metric: BestestMetric) -> Option<f64> {
    use BestestMetric::*;
    Some(match (case_id, metric) {
        // 600: heating 4532.73 vs band [3993, 4504], over the ceiling;
        // cooling 5882.85 moved into [5432, 6162] and retired its baseline.
        ("600", AnnualHeatingLoadKwh) => 4532.727642620939,
        // 640: heating energy 2790.49 vs band [2403, 2682], over the ceiling;
        // cooling 5627.47 has no B8 cooling band.
        ("640", AnnualHeatingEnergyKwh) => 2790.493843965316,
        // 195: heating 4353.11 vs band [3951, 4217], over the ceiling;
        // cooling 699.77 stays in [592, 712]. The emittance-0.1 twin of 395.
        ("195", AnnualHeatingLoadKwh) => 4353.105031960523,
        // 900: heating 1862.98 vs band [1379, 1814], over the ceiling;
        // cooling 2564.34 stays in [2267, 2714].
        ("900", AnnualHeatingLoadKwh) => 1862.9757263813262,
        // 920: heating 3609.65 vs band [2956, 3607], over the ceiling;
        // cooling 2949.31 stays in [2549, 3128].
        ("920", AnnualHeatingLoadKwh) => 3609.6488109216457,
        // 950: cooling 817.86 vs band [586, 707], over the ceiling.
        ("950", AnnualCoolingLoadKwh) => 817.8551414650674,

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
// zone air responds almost instantaneously to solar gains and infiltration:
// heating and cooling loads are dominated by steady-state U-value heat
// transfer rather than transient storage. This makes Case 600 the baseline
// against which high-mass Case 900 is compared: the load difference between
// the two isolates the thermal-mass effect. Denver TMY3 climate (cold winter,
// hot summer, large diurnal swing) ensures both heating and cooling are
// exercised. Metrics: annual heating load [3993, 4504] kWh (ASHRAE
// 140-2023 Annex B8 Table B8-1), annual cooling load [5432, 6162] kWh
// (Table B8-2).
//
// Drift lock: annual heating sits above its band ceiling on a measured
// baseline while annual cooling sits inside its band on a zero-ULP pin. See
// `drift_baseline`.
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
// are acutely sensitive to initialization: the slab carries thermal memory
// across seasons; concrete inner nodes retain excess heat long after zone air
// has equilibrated, shifting the seasonal load balance. Denver TMY3 climate
// (large diurnal swing, cold winter) drives both heating and cooling loads.
// Reference bands from ASHRAE 140-2023 Annex B8: annual heating load
// [1379, 1814] kWh (Table B8-1), annual cooling load [2267, 2714] kWh
// (Table B8-2). ASHRAE 140 bands are published oracles and must NOT be
// widened; the current out-of-band heating row is drift-locked at its
// measured baseline while annual cooling is in band.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_900() {
    let case = core_cases().into_iter().find(|c| c.id == "900").unwrap();
    run_single_case(&case);
}

// BESTEST Case 600FF: lightweight free-float envelope (no HVAC).
// Same wood-frame construction as Case 600 but with the thermostat removed:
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
// Peak 66.01 C and minimum -12.83 C both sit inside their bands on zero-ULP
// pins.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_600ff() {
    let case = core_cases().into_iter().find(|c| c.id == "600FF").unwrap();
    run_single_case(&case);
}

// BESTEST Case 900FF: heavyweight free-float envelope (no HVAC).
// 100 mm concrete walls and 80 mm concrete floor slab on 1.007 m insulation
// (R≈25 m²·K/W) create a long thermal time constant: concrete stores heat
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
// Root-cause fixes applied: free-float init uses outdoor temperature,
// internal gains use the standard's radiant fraction (ASHRAE 140-2017
// Addendum a Section 5.2.1.7: 60% radiative, 40% convective), glazed walls
// assemble their material layers at net opaque area, and outdoor windows
// use the live site exterior convection and longwave balance. Peak 44.73 C
// and minimum 0.73 C both sit inside their B8 bands on zero-ULP pins.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_900ff() {
    let case = core_cases().into_iter().find(|c| c.id == "900FF").unwrap();
    run_single_case(&case);
}

// BESTEST Case 640: setback thermostat on lightweight building.
// Identical to Case 600 construction (wood-frame, low thermal mass) but with
// a 10 °C night setback: heating setpoint drops from 20 °C to 10 °C from
// 23:00-07:00. The thermostat schedule means the building is allowed to
// cool overnight, and must recover each morning: the pick-up load during
// the morning warm-up is a significant fraction of annual heating energy.
// Low thermal mass is critical here: in a lightweight building the zone
// temperature drops quickly during setback and rises quickly on recovery,
// so the annual heating energy reduction from setback is modest but
// predictable. Comparing Case 640 heating energy (~30-45% below Case 600)
// against the reference band validates that the model correctly handles
// thermostat scheduling, setpoint switching, and the transient thermal
// response during recovery. Metric: annual heating energy [2403, 2682] kWh
// (ASHRAE 140-2023 Annex B8 Table B8-1).
//
// Drift lock: the full-column airflow correction moved annual heating energy
// above the band ceiling; see `drift_baseline`.
#[test]
// Drift lock: see `drift_baseline`.
fn bestest_case_640() {
    let case = core_cases().into_iter().find(|c| c.id == "640").unwrap();
    run_single_case(&case);
}

// Cases 920, 195 and 395: the fixtures and their ASHRAE 140-2023 Annex B8
// bands are committed (`cases.rs`, `reference_bands.rs`), and the annual
// band tests below run. Case 195 (heating 4353.105032, cooling 699.772854)
// has cooling in band and heating above the ceiling on a measured drift
// baseline; Case 395 (heating 4918.626318, cooling 10.443695) has both rows
// in band on its zero-ULP pins; 920 cooling (2949.305428) lands in band while
// its heating (3609.648811) sits above the ceiling on a drift lock. Both 195
// and 395 are structural zero-column-coupling controls; both were re-measured
// with the combined physics and the corrected timber floor. No band widened.

/// Cases 195 and 395 carry zero infiltration, no windows, and only
/// `rad_frac > 0` exterior surfaces, so their active column-coupling list is
/// empty on every step. That emptiness makes them structural controls for the
/// uncoupled operator: a nonzero LWR column coupling would move the pins.
/// Both cases were re-measured with the combined physics and carry current
/// zero-ULP pins (Case 195 also carries its out-of-band heating baseline).
#[test]
fn in_depth_cases_are_zero_column_coupling_controls() {
    for id in ["195", "395"] {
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
        let snapshot = dwelling.thermal_solver().snapshot_state();
        assert!(
            snapshot.last_coupling.is_empty(),
            "case {id}: the zero-column control must carry no active column coupling, got {:?}",
            snapshot.last_coupling
        );
        assert!(
            snapshot
                .last_diag_coupling
                .as_ref()
                .is_none_or(Vec::is_empty),
            "case {id}: the production AshraeSimple control carries no diagonal coupling either"
        );
    }
}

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
// against its bands, the surface's proof), and Case 950 (Case 650 with the
// high-mass materials) runs its annual cooling load above the [586, 707]
// band ceiling (ASHRAE 140-2023 Annex B8 Table B8-2) on a drift lock, with
// the heating load exactly zero. The case's divergence was the engine's airflow coupling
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
// network); the per-step full-column Woodbury coupling keeps only the
// residual: the operating density's ratio and the infiltration and
// natural-ventilation shares. See docs/PHYSICS_DECISIONS.md, "Scheduled
// ventilation flow joins the discretized RC model".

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
// [4186, 4945] kWh (ASHRAE 140-2023 Annex B8 Table B8-2); the additive
// night-ventilation combination puts cooling at 4735.47 kWh inside the band.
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
/// Matrix exchange and full-column Woodbury coupling are accounted exactly;
/// the remaining production residual is limited to the documented port-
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
        "[residual-ff] 600FF zone air balance residual: max |r| = {max_abs:.6e} W \
         (step {max_step}), mean |r| = {mean_abs:.6e} W over {n} steps"
    );
    // The simulated year: the 600FF fixture runs 2024, a leap year whose
    // Feb 29 is not simulated over this typical file, so the engine's own
    // step count (8736) is the full year, not the calendar's 8760.
    assert_eq!(
        n, 8736,
        "600FF should run the full simulated year (the engine's own step count)"
    );
    // Full-column Woodbury coupling absorbs the committed corrections and the
    // zone-column within-step absorption into the balance terms, so the
    // discrete operator closure is machine precision on the free-float year.
    assert!(
        max_abs < 1e-10,
        "freefloat zone air balance residual max {max_abs:.3e} W at step {max_step} \
         (mean {mean_abs:.3e} W) exceeds the discrete operator closure; suspect \
         a mis-wired or mislabeled gain"
    );
    assert!(
        mean_abs < 1e-10,
        "freefloat zone air balance residual mean {mean_abs:.3e} W exceeds the \
         discrete operator closure"
    );
}

/// ASHRAE 140-2023 Annex B8 Table B8-5 requires Case 900FF free-float zone
/// temperature extremes to sit inside [43.3, 46.0] C (peak) and [0.6, 2.2] C
/// (minimum). Both bounds come directly from the shared pinned bands without
/// widening or tolerances.
#[test]
fn case_900ff_free_float_extremes_sit_inside_b8_bands() {
    let case = core_cases()
        .into_iter()
        .find(|c| c.id == "900FF")
        .expect("case 900FF is in the core set");
    let observation = run_case(&case);
    let bands = core_reference_bands("900FF");
    let checks = evaluate_bands(&observation, &bands);
    assert_eq!(
        checks.len(),
        2,
        "case 900FF pins both peak and minimum free-float B8 bands"
    );
    let failures: Vec<String> = checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| {
            let distance = if check.value < check.min {
                check.value - check.min
            } else {
                check.value - check.max
            };
            format!(
                "case 900FF {} = {:.4} C sits outside B8 band [{:.1}, {:.1}] C by {:+.4} C",
                check.metric, check.value, check.min, check.max, distance
            )
        })
        .collect();
    assert!(
        failures.is_empty(),
        "ASHRAE 140-2023 Case 900FF free-float extremes fell outside B8 bands:\n{}",
        failures.join("\n")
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
