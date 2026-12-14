//! Psychrometric coil physics: SHR solver, bypass factor, Ao factor, and supply temperature.

use hares_physics::{
    air_properties::moist_air_density_kg_m3,
    psychrometrics::{
        EPSILON as PSYCHROMETRIC_PRESSURE_RATIO,
        LATENT_HEAT_VAPORISATION_KJ_KG as VAPOR_LATENT_HEAT_KJ_PER_KG,
        SPECIFIC_HEAT_DRY_AIR_KJ_KG_K as DRY_AIR_CP_KJ_PER_KG_K,
        SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K as VAPOR_CP_KJ_PER_KG_K, dew_point,
        humidity_ratio_from_enthalpy, moist_air_enthalpy, saturation_pressure_pa,
    },
};
use hares_types::HaresError;

const SHR_MIN_HUMIDITY_RATIO: f64 = 1e-7;
const EPSILON: f64 = 1e-9;

const BYPASS_FACTOR_FLOOR: f64 = 0.01;
const ADP_ITERATION_LIMIT: usize = 100;
const ADP_ERROR_TOL: f64 = 0.001;
const SHR_ITERATION_LIMIT: usize = 50;
const ITERATE_TOL_REL: f64 = 1e-5;
const ITERATE_PERTURBATION: f64 = 0.1;

/// Result of the SHR coil calculation, carrying all psychrometric coil state.
#[derive(Debug)]
pub(super) struct CoilResult {
    pub shr: f64,
    /// Apparatus dew point temperature [°C].
    pub adp_temp_c: f64,
    /// Coil bypass factor [-].
    pub bypass_factor: f64,
    /// Supply air dry-bulb temperature [°C]: T_adp + BF * (T_entering - T_adp).
    pub supply_temp_c: f64,
}

pub(super) fn calculate_shr(
    db_in_c: f64,
    w_in: f64,
    p_kpa: f64,
    q_w: f64,
    flow_m3_s: f64,
    ao: f64,
) -> crate::Result<CoilResult> {
    if w_in <= SHR_MIN_HUMIDITY_RATIO || q_w <= 0.0 || flow_m3_s <= 0.0 {
        return Ok(CoilResult {
            shr: 1.0,
            adp_temp_c: db_in_c,
            bypass_factor: 1.0,
            supply_temp_c: db_in_c,
        });
    }

    let mfr = calculate_mass_flow_rate(db_in_c, w_in, p_kpa, flow_m3_s);
    let bf = if mfr > 0.0 { libm::exp(-ao / mfr) } else { 0.0 };

    let h_in = moist_air_enthalpy(db_in_c, w_in);
    let d_h = if mfr > 0.0 { q_w / mfr } else { 0.0 };
    let h_adp = h_in - d_h / (1.0 - bf);

    let p_pa = p_kpa * 1000.0;
    let mut t_adp = dew_point(w_in.max(SHR_MIN_HUMIDITY_RATIO), p_pa);
    let mut t_adp_1 = t_adp;
    let mut t_adp_2 = t_adp;
    let mut w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
    let mut err = h_adp - moist_air_enthalpy(t_adp, w_adp);
    let mut err1 = err;
    let mut err2 = err;

    let mut shr_converged = false;
    for i in 1..=SHR_ITERATION_LIMIT {
        w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
        err = h_adp - moist_air_enthalpy(t_adp, w_adp);
        let (next, cvg, next_t1, next_e1, next_t2, next_e2) =
            iterate(t_adp, err, t_adp_1, err1, t_adp_2, err2, i);
        t_adp = next;
        t_adp_1 = next_t1;
        err1 = next_e1;
        t_adp_2 = next_t2;
        err2 = next_e2;
        if cvg {
            shr_converged = true;
            break;
        }
    }

    if !shr_converged {
        return Err(HaresError::Equipment(format!(
            "calculate_shr failed to converge after {SHR_ITERATION_LIMIT} iterations (err={err:.6})"
        )));
    }

    // ── ADP guard: apparatus dew point must not exceed entering dry-bulb ──
    //
    // Under extreme temperature/humidity combinations (e.g. outdoor 50 °C
    // with high latent load and small bypass factor) the enthalpy-based ADP
    // calculation can produce t_adp > db_in_c, yielding non-physical
    // supply-air reheat without external energy. Clamp to db_in_c and treat
    // as fully dry coil (SHR = 1.0), matching the guard in
    // `coil_bypass_factor` and EnergyPlus WaterCoils.cc:383.
    //
    let adp_exceeds_dbt = t_adp > db_in_c;
    if adp_exceeds_dbt {
        t_adp = db_in_c;
        // ASHRAE HoF 2021 Ch.1 Eq.22: w_sat at the clamped temperature
        // ensures w_adp is consistent for the clamped state.
        w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
        #[cfg(feature = "observe")]
        tracing::debug!(
            entering_db_c = db_in_c,
            "ADP exceeds entering dry-bulb — clamped to entering temperature"
        );
    }

    let shr = if adp_exceeds_dbt {
        1.0
    } else {
        let h_tin_wadp = moist_air_enthalpy(db_in_c, w_adp);
        let denom = h_in - h_adp;
        if denom != 0.0 {
            ((h_tin_wadp - h_adp) / denom).min(1.0)
        } else {
            1.0
        }
    };

    let supply_temp_c = t_adp + bf * (db_in_c - t_adp);

    Ok(CoilResult {
        shr,
        adp_temp_c: t_adp,
        bypass_factor: bf,
        supply_temp_c,
    })
}

pub(super) fn coil_ao_factor(
    db_in_c: f64,
    w_in: f64,
    p_kpa: f64,
    q_w: f64,
    flow_m3_s: f64,
    shr: f64,
) -> crate::Result<f64> {
    let bf = coil_bypass_factor(db_in_c, w_in, p_kpa, q_w, flow_m3_s, shr)?;
    let mfr = calculate_mass_flow_rate(db_in_c, w_in, p_kpa, flow_m3_s);
    Ok(-libm::log(bf) * mfr)
}

pub(super) fn coil_bypass_factor(
    db_in_c: f64,
    w_in: f64,
    p_kpa: f64,
    q_w: f64,
    flow_m3_s: f64,
    shr: f64,
) -> crate::Result<f64> {
    let mfr = calculate_mass_flow_rate(db_in_c, w_in, p_kpa, flow_m3_s);
    if mfr <= 0.0 {
        return Ok(BYPASS_FACTOR_FLOOR);
    }

    let d_h = q_w / mfr;
    let h_in = moist_air_enthalpy(db_in_c, w_in);
    let h_tin_wout = h_in - (1.0 - shr) * d_h;
    let w_out = humidity_ratio_from_enthalpy(db_in_c, h_tin_wout).max(0.0);
    let d_w = w_in - w_out;

    let h_out = h_in - d_h;
    let t_out = t_dry_bulb_from_enthalpy_and_humidity_ratio(h_out, w_out);
    let p_pa = p_kpa * 1000.0;

    let mut t_adp = dew_point(w_out.max(SHR_MIN_HUMIDITY_RATIO), p_pa);

    if shr == 1.0 {
        let w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
        let h_adp = moist_air_enthalpy(t_adp, w_adp);
        let bf = (h_out - h_adp) / (h_in - h_adp);
        return Ok(bf.max(BYPASS_FACTOR_FLOOR));
    }

    // Outlet RH > 100% is physically infeasible but can occur at low airflow
    // rates (e.g. 320 CFM/ton for room AC with SHR=0.75 at AHRI rated conditions).
    // OCHRE prints a warning but continues rather than aborting; we match
    // that error-recovery choice.
    // Ref: vendors/OCHRE/ochre/utils/equipment.py:839
    // Ref: EnergyPlus issue #10738 (DX coil negative bypass factor)

    let d_t = db_in_c - t_out;
    if d_t.abs() < EPSILON {
        return Ok(BYPASS_FACTOR_FLOOR);
    }
    let m_c = d_w / d_t;

    // ADP iteration: bisection-halving on sign change, matching OCHRE/EnergyPlus.
    // W_ADP = saturation humidity ratio at T_ADP (100% RH). OCHRE calls
    // GetHumRatioFromTWetBulb(T_ADP, T_ADP, P), which reduces to the saturation
    // humidity ratio when T_DB == T_WB (the psychrometer equation cancels).
    // Using humidity_ratio_from_rel_hum(t_adp, 1.0) matches that exactly.
    // Ref: vendors/OCHRE/ochre/utils/equipment.py:845-870
    let mut cnt = 0usize;
    let mut tol = 1.0;
    let mut err_last = 100.0_f64;
    let mut d_t_adp = 5.0_f64;
    while cnt < ADP_ITERATION_LIMIT && tol > ADP_ERROR_TOL {
        if cnt > 0 {
            t_adp += d_t_adp;
        }

        let w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
        let m = (w_in - w_adp) / (db_in_c - t_adp);
        let err = (m - m_c) / m_c;

        if err > 0.0 && err_last < 0.0 {
            d_t_adp = -d_t_adp / 2.0;
        }
        if err < 0.0 && err_last > 0.0 {
            d_t_adp = -d_t_adp / 2.0;
        }

        tol = err.abs();
        err_last = err;
        cnt += 1;
    }

    if cnt >= ADP_ITERATION_LIMIT && tol > ADP_ERROR_TOL {
        return Err(HaresError::Equipment(format!(
            "coil_bypass_factor failed to converge after {ADP_ITERATION_LIMIT} iterations (tol={tol:.6})"
        )));
    }

    if db_in_c - t_adp <= 0.0 {
        return Ok(BYPASS_FACTOR_FLOOR);
    }

    // ── Enthalpy-based bypass factor (EnergyPlus / OCHRE) ──
    //
    // BF = (h_out − h_ADP) / (h_in − h_ADP)
    //
    // The alternative temperature-based formula BF = (T_out − T_ADP)/(T_in − T_ADP)
    // is only valid for sensible-only coils (SHR ≈ 1). For wet coils, the
    // temperature form ignores the latent contribution and under-predicts BF by
    // 5–20% depending on humidity ratio. The enthalpy form correctly accounts
    // for both sensible and latent heat transfer across the coil surface.
    //
    // Ref: ASHRAE HOF 2021 Ch. 17 — coil bypass factor method (enthalpy form);
    //      CBF = exp(−NTU) per EnergyPlus DXCoils.cc:9627;
    //      vendors/OCHRE/ochre/utils/equipment.py:872-874
    let w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
    let h_adp = moist_air_enthalpy(t_adp, w_adp);
    let bf = (h_out - h_adp) / (h_in - h_adp);
    Ok(bf.max(BYPASS_FACTOR_FLOOR))
}

fn humidity_ratio_from_rel_hum(t_db_c: f64, rel_hum: f64, p_pa: f64) -> f64 {
    let rel_hum = rel_hum.clamp(0.0, 1.0);
    let vap = rel_hum * saturation_pressure_pa(t_db_c);
    PSYCHROMETRIC_PRESSURE_RATIO * vap / (p_pa - vap)
}

fn t_dry_bulb_from_enthalpy_and_humidity_ratio(h_j_kg: f64, w: f64) -> f64 {
    let h_kj_kg = h_j_kg / 1000.0;
    (h_kj_kg - VAPOR_LATENT_HEAT_KJ_PER_KG * w)
        / (DRY_AIR_CP_KJ_PER_KG_K + VAPOR_CP_KJ_PER_KG_K * w)
}

fn calculate_mass_flow_rate(db_in_c: f64, w_in: f64, p_kpa: f64, flow_m3_s: f64) -> f64 {
    // ── Deviation from OCHRE: dry-air mass flow ──
    //
    // ASHRAE HOF Ch.1 Eq.30 defines moist-air enthalpy h [J/kg_da] per unit
    // mass of DRY air. The energy balance Q = ṁ × Δh therefore requires ṁ on
    // the same dry-air basis: ṁ_da = V̇ × ρ_da [kg_da/s].
    //
    // OCHRE uses psychrolib.GetMoistAirDensity which returns ρ_moist =
    // (1+W)/v_da, giving ṁ_moist = V̇ × ρ_moist. This mixes a moist-air
    // mass flow with a dry-air enthalpy, producing a ~1% error in dH and all
    // downstream quantities (BF, ADP, Ao) at typical humidity ratios.
    //
    // Reference: ASHRAE HOF 2021 Ch.1 §1.8 "Thermodynamic Properties of
    // Moist Air" -- all specific properties are per kg dry air.
    // Ref: EnergyPlus `PsyRhoAirFnPbTdbW` also returns ρ_da.
    let rho_da = moist_air_density_kg_m3(p_kpa * 1000.0, db_in_c, w_in.max(0.0));
    flow_m3_s * rho_da
}

fn iterate(
    x0: f64,
    f0: f64,
    mut x1: f64,
    mut f1: f64,
    mut x2: f64,
    mut f2: f64,
    icount: usize,
) -> (f64, bool, f64, f64, f64, f64) {
    let tol_rel = ITERATE_TOL_REL;
    let small = EPSILON;
    let dx = ITERATE_PERTURBATION;

    if (x0 - x1).abs() < tol_rel * x0.abs().max(small) && icount != 1 || f0 == 0.0 {
        return (x0, true, x1, f1, x2, f2);
    }

    let mut mode = if icount == 1 {
        1
    } else if icount == 2 {
        2
    } else {
        3
    };

    let mut x_new = 0.0;

    if mode == 3 {
        if x0 == x1 {
            x1 = x2;
            f1 = f2;
            mode = 2;
        } else if x0 == x2 {
            mode = 2;
        } else {
            let c = ((f2 - f0) / (x2 - x0) - (f1 - f0) / (x1 - x0)) / (x2 - x1);
            let b = (f1 - f0) / (x1 - x0) - (x1 + x0) * c;
            let a = f0 - (b + c * x0) * x0;

            if c.abs() < small || ((a + (b + c * x1) * x1 - f1) / f1).abs() > small {
                mode = 2;
            } else {
                let d = b * b - 4.0 * a * c;
                if d < 0.0 {
                    mode = 2;
                } else {
                    if d > 0.0 {
                        x_new = (-b + d.sqrt()) / (2.0 * c);
                        let x_other = -x_new - b / c;
                        if (x_new - x0).abs() > (x_other - x0).abs() {
                            x_new = x_other;
                        }
                    } else {
                        x_new = -b / (2.0 * c);
                    }

                    if f1 * f0 > 0.0 && f2 * f0 > 0.0 {
                        if f2.abs() > f1.abs() {
                            x2 = x1;
                            f2 = f1;
                        }
                    } else if f2 * f0 > 0.0 {
                        x2 = x1;
                        f2 = f1;
                    }
                    x1 = x0;
                    f1 = f0;
                }
            }
        }
    }

    if mode == 2 {
        let denom = x1 - x0;
        // Diverges from OCHRE's secant path: guard the degenerate x1==x0 case
        // to avoid division by zero and fall back to perturbation mode.
        if denom.abs() < small {
            mode = 1;
        } else {
            let m = (f1 - f0) / denom;
            if m == 0.0 {
                mode = 1;
            } else {
                x_new = x0 - f0 / m;
                x2 = x1;
                f2 = f1;
                x1 = x0;
                f1 = f0;
            }
        }
    }

    if mode == 1 {
        x_new = if x0.abs() > small {
            x0 * (1.0 + dx)
        } else {
            dx
        };
        x2 = x1;
        f2 = f1;
        x1 = x0;
        f1 = f0;
    }

    (x_new, false, x1, f1, x2, f2)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod coil_psychrometric_tests {
    use super::*;

    // AHRI 210/240 rated indoor conditions.
    const T_DB: f64 = 26.67; // 80 °F
    const W_IN: f64 = 0.011159; // psychrometric humidity ratio at T_DB=26.67°C, T_WB=19.44°C, P=101325 Pa (AHRI 210/240)
    const P_KPA: f64 = 101.325;
    // 3-ton unit
    const Q_W: f64 = 10_550.5;
    const FLOW_M3S: f64 = 0.49554;

    // ------------------------------------------------------------------
    // Test 1: Bypass factor at AHRI rated conditions, SHR = 0.70.
    // Reference: psychrolib with dry-air mass flow (ASHRAE HOF Ch.1).
    // HARES uses ṁ_da (not ṁ_moist) so BF ≈ 0.154 vs OCHRE's 0.163.
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_ahri_rated_shr_070() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        assert!(
            (bf - 0.154).abs() < 0.005,
            "BF at SHR=0.70: expected 0.154 ± 0.005 (dry-air basis), got {bf:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test 2: Bypass factor at AHRI rated conditions, SHR = 0.74.
    // Reference: psychrolib with dry-air mass flow (ASHRAE HOF Ch.1).
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_ahri_rated_shr_074() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.74).unwrap();
        assert!(
            (bf - 0.040).abs() < 0.005,
            "BF at SHR=0.74: expected 0.040 ± 0.005 (dry-air basis), got {bf:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test 3: Round-trip: compute Ao from SHR=0.70, feed to calculate_shr,
    // recover SHR ≈ 0.70.
    // Reference: ASHRAE psychrometric consistency.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_round_trip_ahri_conditions() {
        let ao = coil_ao_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        let result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, ao).unwrap();
        assert!(
            (result.shr - 0.70).abs() < 0.002,
            "Round-trip SHR: expected 0.70 ± 0.002, got {:.5}",
            result.shr
        );
    }

    // ------------------------------------------------------------------
    // Test 4: Ao factor at AHRI rated conditions, SHR = 0.70.
    // Ao = -ln(BF) × ṁ_da. Reference: psychrolib dry-air basis.
    // ------------------------------------------------------------------
    #[test]
    fn coil_ao_factor_ahri_rated() {
        let ao = coil_ao_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        assert!(
            (ao - 1.072).abs() < 0.02,
            "Ao at SHR=0.70: expected 1.072 ± 0.02 kg/s (dry-air basis), got {ao:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test 5: Very low humidity (below SHR_MIN_HUMIDITY_RATIO) → SHR = 1.0.
    // Physics: dry air has no latent load.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_dry_coil_returns_one() {
        let result = calculate_shr(T_DB, 1e-8, P_KPA, Q_W, FLOW_M3S, 1.0).unwrap();
        assert_eq!(
            result.shr, 1.0,
            "SHR must be exactly 1.0 for W < SHR_MIN_HUMIDITY_RATIO"
        );
    }

    // ------------------------------------------------------------------
    // Test 6: Zero capacity → SHR = 1.0.
    // Physics: no cooling means no latent removal.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_zero_capacity_returns_one() {
        let result = calculate_shr(T_DB, W_IN, P_KPA, 0.0, FLOW_M3S, 1.0).unwrap();
        assert_eq!(result.shr, 1.0, "SHR must be exactly 1.0 when Q = 0");
    }

    // ------------------------------------------------------------------
    // Test 7: High humidity case that should clamp BF to floor (0.01).
    // Reference: EnergyPlus issue #10738 (negative bypass factor).
    // ------------------------------------------------------------------
    #[test]
    fn bypass_factor_floor_clamps_to_001() {
        let bf = coil_bypass_factor(29.44, 0.014690, P_KPA, Q_W, FLOW_M3S, 0.68).unwrap();
        assert_eq!(
            bf, BYPASS_FACTOR_FLOOR,
            "High-humidity case must clamp to BYPASS_FACTOR_FLOOR (0.01), got {bf:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test 9: Normal AHRI conditions with valid Ao converges (Ok, not Err).
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_ahri_conditions_converges() {
        let ao = coil_ao_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        let result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, ao);
        assert!(
            result.is_ok(),
            "calculate_shr must converge at AHRI conditions, got {:?}",
            result.err()
        );
    }

    // ------------------------------------------------------------------
    // Test 10: Zero airflow → mass flow = 0 → BF = BYPASS_FACTOR_FLOOR.
    // Physics: no airflow means coil cannot operate.
    // ------------------------------------------------------------------
    #[test]
    fn bypass_factor_zero_mass_flow_returns_floor() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, 0.0, 0.70).unwrap();
        assert_eq!(
            bf, BYPASS_FACTOR_FLOOR,
            "Zero flow must return BYPASS_FACTOR_FLOOR (0.01), got {bf:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test: calculate_shr at AHRI nominal conditions returns SHR well below 1.0.
    //
    // 26.7 °C DB / 19.4 °C WB, rated 3-ton flow and capacity.  The coil
    // operates wet (W_IN > SHR_MIN_HUMIDITY_RATIO), so it must remove latent
    // heat and the SHR must be materially below 1.0.  ASHRAE standard
    // conditions are designed to produce SHR ≈ 0.70.  The lower bound is
    // set at 0.65 to allow round-trip floating-point variation without
    // permitting a dry-coil result.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_nominal_cooling() {
        let ao = coil_ao_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        let result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, ao).unwrap();
        assert!(
            result.shr >= 0.65 && result.shr <= 1.0,
            "nominal cooling SHR must be in [0.65, 1.0], got {:.5}",
            result.shr
        );
        // Also assert the result is close to the target 0.70 (within 1%).
        assert!(
            (result.shr - 0.70).abs() < 0.01,
            "nominal cooling SHR must be within 1% of 0.70, got {:.5}",
            result.shr
        );
    }

    // ------------------------------------------------------------------
    // Test: high inlet humidity (W > 0.014 kg/kg) drives latent load up,
    // pushing SHR below 0.8.
    //
    // At 29.44 °C DB (85 °F) and 22.78 °C WB (73 °F), W ≈ 0.01469 kg/kg --
    // above the 0.014 threshold specified in the task.  The larger latent
    // fraction relative to total capacity forces SHR < 0.8.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_high_humidity() {
        // 29.44 °C DB / 22.78 °C WB at 101.325 kPa → W ≈ 0.01469 kg/kg.
        // Higher dewpoint means the coil works harder on dehumidification.
        let db_c: f64 = 29.44;
        let w_high: f64 = 0.01469; // > 0.014 kg/kg
        let shr_seed: f64 = 0.70;
        let ao = coil_ao_factor(db_c, w_high, P_KPA, Q_W, FLOW_M3S, shr_seed).unwrap();
        let result = calculate_shr(db_c, w_high, P_KPA, Q_W, FLOW_M3S, ao).unwrap();
        assert!(
            result.shr > 0.55 && result.shr < 0.8,
            "high-humidity SHR must be in [0.55, 0.8], got {:.5}",
            result.shr
        );
    }

    // Helper: call coil_bypass_factor and recover ADP via calculate_shr round-trip.
    fn bypass_factor_with_adp(
        db_in_c: f64,
        w_in: f64,
        p_kpa: f64,
        q_w: f64,
        flow_m3_s: f64,
        shr: f64,
    ) -> (f64, f64) {
        let bf = coil_bypass_factor(db_in_c, w_in, p_kpa, q_w, flow_m3_s, shr).unwrap();
        let ao = coil_ao_factor(db_in_c, w_in, p_kpa, q_w, flow_m3_s, shr).unwrap();
        let result = calculate_shr(db_in_c, w_in, p_kpa, q_w, flow_m3_s, ao).unwrap();
        (bf, result.adp_temp_c)
    }

    // ------------------------------------------------------------------
    // Test 1b: Verify ADP temperature at SHR = 0.70 via round-trip.
    // Reference: ASHRAE/OCHRE cross-validation, T_ADP = 11.77°C.
    // ------------------------------------------------------------------
    #[test]
    fn adp_temperature_ahri_rated_shr_070() {
        let (_, t_adp) = bypass_factor_with_adp(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70);
        assert!(
            (t_adp - 11.77).abs() < 0.1,
            "T_ADP at SHR=0.70: expected 11.77 ± 0.1°C, got {t_adp:.3}°C"
        );
    }

    // ------------------------------------------------------------------
    // Test 2b: Verify ADP temperature at SHR = 0.74 via round-trip.
    // Reference: ASHRAE/OCHRE cross-validation, T_ADP = 12.79°C.
    // ------------------------------------------------------------------
    #[test]
    fn adp_temperature_ahri_rated_shr_074() {
        let (_, t_adp) = bypass_factor_with_adp(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.74);
        assert!(
            (t_adp - 12.79).abs() < 0.1,
            "T_ADP at SHR=0.74: expected 12.79 ± 0.1°C, got {t_adp:.3}°C"
        );
    }

    // ------------------------------------------------------------------
    // Test: Pathological inputs force calculate_shr to exhaust the
    // SHR_ITERATION_LIMIT and return Err.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_non_convergence_returns_error() {
        // Ao=0 makes BF = exp(0) = 1.0, so d_h/(1-BF) = inf and h_adp = -inf.
        // The iterate root-finder receives NaN errors and cannot converge.
        let result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.0);
        assert!(
            result.is_err(),
            "pathological Ao=0.0 must fail to converge, got {:?}",
            result
        );
    }

    // ------------------------------------------------------------------
    // Test: SHR = 1.0 takes the enthalpy-only bypass factor path.
    // BF must be in [BYPASS_FACTOR_FLOOR, 1.0].
    // ------------------------------------------------------------------
    #[test]
    fn bypass_factor_shr_one_uses_enthalpy_path() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 1.0).unwrap();
        assert!(
            (BYPASS_FACTOR_FLOOR..=1.0).contains(&bf),
            "SHR=1.0 BF must be in [{BYPASS_FACTOR_FLOOR}, 1.0], got {bf:.5}"
        );
    }

    // ------------------------------------------------------------------
    // Test: coil_ao_factor with zero airflow.
    //
    // zero flow → mfr = 0 → coil_bypass_factor returns BYPASS_FACTOR_FLOOR.
    // Ao = -ln(BYPASS_FACTOR_FLOOR) × 0 = 0.0.
    // Must not panic and must return 0.0.
    // ------------------------------------------------------------------
    #[test]
    fn coil_ao_factor_zero_flow() {
        let result = coil_ao_factor(T_DB, W_IN, P_KPA, Q_W, 0.0, 0.70);
        assert!(
            result.is_ok(),
            "coil_ao_factor with zero flow must not return Err, got {:?}",
            result.err()
        );
        let ao = result.unwrap();
        assert!(
            ao.is_finite(),
            "coil_ao_factor with zero flow must return a finite value, got {ao}"
        );
        // mfr = 0 so Ao = -ln(BF) × mfr = -ln(BF) × 0 = 0.
        assert_eq!(
            ao, 0.0,
            "coil_ao_factor with zero flow must return 0.0, got {ao}"
        );
        // Ao=0.0 drives BF=exp(0/mfr)=1.0 (no contact with coil), so calculate_shr
        // must return SHR=1.0 (no dehumidification) or return Err -- but must not panic.
        let shr_result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, 0.0, ao);
        if let Ok(result) = shr_result {
            assert_eq!(
                result.shr, 1.0,
                "calculate_shr with Ao=0 and zero flow must return SHR=1.0, got {:.6}",
                result.shr
            )
        } // non-convergence is also an acceptable outcome for Ao=0
    }

    // ------------------------------------------------------------------
    // Test: coil_bypass_factor with inputs that drive d_t = db_in_c - t_out
    // toward zero.
    //
    // When d_t ≈ 0 the slope m_c = d_w / d_t is effectively infinite, which
    // is the near-zero-denominator path.  Using SHR = 0.9999 (nearly sensible)
    // at high capacity makes h_out very close to h_in, so t_out ≈ t_in and
    // d_t is tiny.  The function must return BYPASS_FACTOR_FLOOR (not NaN,
    // not a panic, not a value outside [BYPASS_FACTOR_FLOOR, 1.0]).
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_near_zero_denominator() {
        // SHR=0.9999 drives d_w ≈ 0 and m_c ≈ 0, which exercises the ADP slope
        // guard paths.  The result must not panic, must not return Err, and
        // must return BYPASS_FACTOR_FLOOR because the ADP converges to the dew
        // point, making db_in_c − t_adp < 0 for this high-SHR, high-capacity
        // combination -- triggering the `db_in_c - t_adp <= 0.0` guard at line 383.
        let result = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.9999);
        assert!(
            result.is_ok(),
            "coil_bypass_factor near-zero d_t must not return Err, got {:?}",
            result.err()
        );
        let bf = result.unwrap();
        assert_eq!(
            bf, BYPASS_FACTOR_FLOOR,
            "near-zero-denominator guard must return exactly BYPASS_FACTOR_FLOOR, got {bf:.6}"
        );
    }

    // ------------------------------------------------------------------
    // ADP guard: apparatus dew point clamped to entering dry-bulb.
    //
    // When the enthalpy-based ADP calculation produces t_adp > db_in_c
    // (possible with supersaturated entering air and a small d_h), the
    // guard clamps t_adp to db_in_c and sets SHR = 1.0, matching the
    // guard in `coil_bypass_factor` and EnergyPlus WaterCoils.cc.
    // ------------------------------------------------------------------

    /// Construct inputs that drive ADP above entering dry-bulb: supersaturated
    /// entering air (w_in > w_sat(db_in_c)) with small cooling load so h_adp
    /// stays above h_sat(db_in_c).  The converged t_adp > db_in_c, the guard
    /// clamps it, and SHR is forced to 1.0.
    fn adp_exceeds_dbt_inputs() -> (f64, f64, f64, f64, f64, f64) {
        // 30 °C DB, w = 0.04 kg/kg is supersaturated (w_sat(30°C) ≈ 0.0272).
        // Small capacity (1 kW) and high bypass keep h_adp > h_sat(db_in_c).
        let db_c: f64 = 30.0;
        let w_in: f64 = 0.04;
        let p_kpa: f64 = 101.325;
        let q_w: f64 = 1000.0;
        let flow_m3_s: f64 = 1.0;
        let ao: f64 = 1.0;
        (db_c, w_in, p_kpa, q_w, flow_m3_s, ao)
    }

    #[test]
    fn adp_exceeds_dbt_clamped_to_entering() {
        let (db_c, w_in, p_kpa, q_w, flow_m3_s, ao) = adp_exceeds_dbt_inputs();
        let result = calculate_shr(db_c, w_in, p_kpa, q_w, flow_m3_s, ao).unwrap();
        assert!(
            result.supply_temp_c <= db_c + 1e-10,
            "supply temp {:.6} must not exceed entering dry-bulb {db_c}",
            result.supply_temp_c
        );
        assert_eq!(
            result.adp_temp_c, db_c,
            "ADP must be clamped to entering dry-bulb {db_c}, got {:.6}",
            result.adp_temp_c
        );
    }

    #[test]
    fn adp_clamp_sets_shr_to_one() {
        let (db_c, w_in, p_kpa, q_w, flow_m3_s, ao) = adp_exceeds_dbt_inputs();
        let result = calculate_shr(db_c, w_in, p_kpa, q_w, flow_m3_s, ao).unwrap();
        assert_eq!(
            result.shr, 1.0,
            "clamped ADP must force SHR = 1.0 (dry coil), got {:.6}",
            result.shr
        );
    }

    /// Normal 30 °C / 60% RH entering air with rated 3-ton capacity.
    /// ADP converges well below entering dry-bulb; the new guard must not
    /// interfere with the psychrometric calculation.
    #[test]
    fn adp_guard_regression_normal_conditions() {
        // 30 °C DB, 60% RH at 101.325 kPa → W ≈ 0.016 kg/kg.
        let db_c: f64 = 30.0;
        let w_in: f64 = 0.0160;
        let p_kpa: f64 = 101.325;
        let flow_m3_s: f64 = 0.49554;
        // 3-ton rated capacity, compute Ao for consistency.
        let q_w: f64 = 10_550.5;
        let ao = coil_ao_factor(db_c, w_in, p_kpa, q_w, flow_m3_s, 0.70).unwrap();
        let result = calculate_shr(db_c, w_in, p_kpa, q_w, flow_m3_s, ao).unwrap();

        assert!(
            result.shr > 0.5 && result.shr < 1.0,
            "normal conditions SHR must be in (0.5, 1.0), got {:.6}",
            result.shr
        );
        assert!(
            result.adp_temp_c < db_c - 1.0,
            "normal conditions ADP {:.6} must be well below entering {db_c}",
            result.adp_temp_c
        );
        assert!(
            result.supply_temp_c < db_c,
            "normal conditions supply temp {:.6} must be below entering {db_c}",
            result.supply_temp_c
        );
    }
}
