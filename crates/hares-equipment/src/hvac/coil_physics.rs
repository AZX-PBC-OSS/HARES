//! Psychrometric coil physics: SHR solver, bypass factor, Ao factor, and supply temperature.

use hares_physics::{
    air_properties::moist_air_density_kg_m3,
    constants::KJ_TO_J,
    psychrometrics::{
        EPSILON as PSYCHROMETRIC_PRESSURE_RATIO,
        LATENT_HEAT_VAPORISATION_KJ_KG as VAPOR_LATENT_HEAT_KJ_PER_KG,
        SPECIFIC_HEAT_DRY_AIR_KJ_KG_K as DRY_AIR_CP_KJ_PER_KG_K,
        SPECIFIC_HEAT_WATER_VAPOUR_KJ_KG_K as VAPOR_CP_KJ_PER_KG_K, SaturationBranch, dew_point,
        humidity_ratio_from_enthalpy, moist_air_enthalpy,
        saturation_pressure_derivatives_on_branch, saturation_pressure_pa,
    },
    scalar_solver::{ScalarSample, ScalarSolveError, safeguarded_newton},
};
use hares_types::HaresError;

const SHR_MIN_HUMIDITY_RATIO: f64 = 1e-7;
const EPSILON: f64 = 1e-9;

const BYPASS_FACTOR_FLOOR: f64 = 0.01;
/// Root tolerance in degrees C for the exact apparatus-dew-point solves.
const ADP_SOLVER_TOL_C: f64 = 1e-10;
/// Iteration budget shared by the exact apparatus-dew-point solves.
const ADP_SOLVER_MAX_ITER: u32 = 64;
/// Coldest apparatus dew point the coil solver searches [°C].
const ADP_COLD_LIMIT_C: f64 = -100.0;
/// Warmest dry-bulb the coil solver accepts [°C].
const ADP_HOT_LIMIT_C: f64 = 200.0;
/// Triple point separating the ice and liquid saturation branches [°C].
const ADP_TRIPLE_POINT_C: f64 = 0.01;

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

/// Steady full-on coil sensible heat ratio and diagnostics.
///
/// Returns the dry-coil result for a humidity ratio at or below the minimum,
/// zero capacity, or zero flow, and fails closed with `HaresError::Equipment`
/// for non-finite or out-of-range inputs, entering air at or above its
/// saturation temperature, a non-positive `ao`, or a bypass factor with no
/// heat-exchange path.
pub(super) fn calculate_shr(
    db_in_c: f64,
    w_in: f64,
    p_kpa: f64,
    q_w: f64,
    flow_m3_s: f64,
    ao: f64,
) -> crate::Result<CoilResult> {
    if !db_in_c.is_finite()
        || !w_in.is_finite()
        || !p_kpa.is_finite()
        || !q_w.is_finite()
        || !flow_m3_s.is_finite()
        || !ao.is_finite()
    {
        return Err(HaresError::Equipment(
            "calculate_shr requires finite inputs".to_string(),
        ));
    }
    if p_kpa <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "calculate_shr requires positive pressure, got {p_kpa} kPa"
        )));
    }
    if !(ADP_COLD_LIMIT_C..=ADP_HOT_LIMIT_C).contains(&db_in_c) {
        return Err(HaresError::Equipment(format!(
            "calculate_shr dry-bulb {db_in_c} C outside [-100, 200]"
        )));
    }

    if w_in <= SHR_MIN_HUMIDITY_RATIO || q_w <= 0.0 || flow_m3_s <= 0.0 {
        return Ok(CoilResult {
            shr: 1.0,
            adp_temp_c: db_in_c,
            bypass_factor: 1.0,
            supply_temp_c: db_in_c,
        });
    }

    let p_pa = p_kpa * 1000.0;
    if saturation_pressure_pa(db_in_c) >= p_pa {
        return Err(HaresError::Equipment(format!(
            "calculate_shr dry-bulb {db_in_c} C is at or above its saturation temperature at {p_kpa} kPa"
        )));
    }
    if ao <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "calculate_shr requires a positive coil Ao factor, got {ao}"
        )));
    }

    let mfr = calculate_mass_flow_rate(db_in_c, w_in, p_kpa, flow_m3_s);
    let bf = if mfr > 0.0 { libm::exp(-ao / mfr) } else { 0.0 };
    if 1.0 - bf <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "calculate_shr bypass factor {bf} leaves no heat-exchange path"
        )));
    }

    let h_in = moist_air_enthalpy(db_in_c, w_in);
    let d_h = if mfr > 0.0 { q_w / mfr } else { 0.0 };
    let h_adp = h_in - d_h / (1.0 - bf);

    // The enthalpy-based ADP can sit at or above the entering dry-bulb under
    // extreme temperature/humidity combinations (e.g. outdoor 50 C with high
    // latent load and a small bypass factor), yielding non-physical supply-air
    // reheat without external energy. Clamp to the entering state and treat as
    // a fully dry coil (SHR = 1.0), matching the guard in `coil_bypass_factor`
    // and EnergyPlus WaterCoils.cc:383.
    let (h_sat_db, _) =
        saturated_enthalpy_and_derivative(db_in_c, p_pa, saturation_branch(db_in_c));
    let adp_exceeds_dbt = h_adp >= h_sat_db;
    let t_adp = if adp_exceeds_dbt {
        db_in_c
    } else {
        solve_enthalpy_adp(h_adp, db_in_c, p_pa)?
    };
    let w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
    if adp_exceeds_dbt {
        #[cfg(feature = "observe")]
        tracing::debug!(
            entering_db_c = db_in_c,
            "ADP exceeds entering dry-bulb - clamped to entering temperature"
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

/// Coil bypass factor from the enthalpy balance.
///
/// Returns early for no flow or sensible-only operation, applies
/// `BYPASS_FACTOR_FLOOR` to supersaturated entering air and non-physical
/// bypass results, and fails closed with `HaresError::Equipment` for
/// non-finite or out-of-range inputs, a non-positive process-line slope, or
/// an apparatus dew point that neither saturated branch certifies.
pub(super) fn coil_bypass_factor(
    db_in_c: f64,
    w_in: f64,
    p_kpa: f64,
    q_w: f64,
    flow_m3_s: f64,
    shr: f64,
) -> crate::Result<f64> {
    if !db_in_c.is_finite()
        || !w_in.is_finite()
        || !p_kpa.is_finite()
        || !q_w.is_finite()
        || !flow_m3_s.is_finite()
        || !shr.is_finite()
    {
        return Err(HaresError::Equipment(
            "coil_bypass_factor requires finite inputs".to_string(),
        ));
    }
    if p_kpa <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "coil_bypass_factor requires positive pressure, got {p_kpa} kPa"
        )));
    }
    if !(ADP_COLD_LIMIT_C..=ADP_HOT_LIMIT_C).contains(&db_in_c) {
        return Err(HaresError::Equipment(format!(
            "coil_bypass_factor dry-bulb {db_in_c} C outside [-100, 200]"
        )));
    }

    let p_pa = p_kpa * 1000.0;
    if saturation_pressure_pa(db_in_c) >= p_pa {
        return Err(HaresError::Equipment(format!(
            "coil_bypass_factor dry-bulb {db_in_c} C is at or above its saturation temperature at {p_kpa} kPa"
        )));
    }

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

    if shr == 1.0 {
        let t_adp = dew_point(w_out.max(SHR_MIN_HUMIDITY_RATIO), p_pa);
        let w_adp = humidity_ratio_from_rel_hum(t_adp, 1.0, p_pa);
        let h_adp = moist_air_enthalpy(t_adp, w_adp);
        let bf = (h_out - h_adp) / (h_in - h_adp);
        return Ok(bf.max(BYPASS_FACTOR_FLOOR));
    }

    // Entering air at or above saturation has no dry-bulb margin for the coil
    // surface to sit below: the apparatus dew point would collapse onto the
    // entering state, so the bypass factor takes its floor.
    let (w_sat_db, _, _) =
        saturation_humidity_ratio_derivatives(db_in_c, p_pa, saturation_branch(db_in_c));
    if w_in >= w_sat_db {
        return Ok(BYPASS_FACTOR_FLOOR);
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
    if !m_c.is_finite() || m_c <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "coil_bypass_factor requires a positive apparatus-dew-point slope, got {m_c}"
        )));
    }

    let t_adp = solve_process_line_adp(w_in, db_in_c, m_c, p_pa)?;
    if db_in_c - t_adp <= 0.0 {
        return Ok(BYPASS_FACTOR_FLOOR);
    }

    // Enthalpy-based bypass factor (EnergyPlus / OCHRE).
    //
    // BF = (h_out - h_ADP) / (h_in - h_ADP)
    //
    // The temperature-based formula BF = (T_out - T_ADP)/(T_in - T_ADP) is
    // only valid for sensible-only coils (SHR near 1). For wet coils, the
    // temperature form ignores the latent contribution and under-predicts BF
    // by 5 to 20 percent depending on humidity ratio. The enthalpy form
    // correctly accounts for both sensible and latent heat transfer across
    // the coil surface.
    //
    // Ref: ASHRAE HOF 2021 Ch. 17 coil bypass factor method (enthalpy form);
    //      CBF = exp(-NTU) per EnergyPlus DXCoils.cc:9627;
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

/// The saturation branch a temperature selects: ice at or below the triple
/// point, liquid above it.
fn saturation_branch(t_c: f64) -> SaturationBranch {
    if t_c <= ADP_TRIPLE_POINT_C {
        SaturationBranch::Ice
    } else {
        SaturationBranch::Liquid
    }
}

/// Saturation humidity ratio `W_s(T)` and its first two temperature
/// derivatives on an explicit saturation branch.
fn saturation_humidity_ratio_derivatives(
    t_c: f64,
    p_pa: f64,
    branch: SaturationBranch,
) -> (f64, f64, f64) {
    let d = saturation_pressure_derivatives_on_branch(t_c, branch);
    let p_ws = libm::exp(d.ln_p_pa);
    let denominator = p_pa - p_ws;
    let w_sat = PSYCHROMETRIC_PRESSURE_RATIO * p_ws / denominator;
    let d_w_sat_dt = PSYCHROMETRIC_PRESSURE_RATIO * p_pa * p_ws * d.d_ln_p_dt_per_c
        / (denominator * denominator);
    let d2_w_sat_dt2 = PSYCHROMETRIC_PRESSURE_RATIO
        * p_pa
        * p_ws
        * (d.d_ln_p_dt_per_c * d.d_ln_p_dt_per_c * (denominator + 2.0 * p_ws)
            + d.d2_ln_p_dt2_per_c2 * denominator)
        / (denominator * denominator * denominator);
    (w_sat, d_w_sat_dt, d2_w_sat_dt2)
}

/// Saturated-air enthalpy [J/kg dry air] and its temperature derivative
/// [J/(kg K)] on an explicit saturation branch.
///
/// The derivative mirrors [`moist_air_enthalpy`]'s humidity-ratio floor: a
/// floored constant contributes no slope.
fn saturated_enthalpy_and_derivative(t_c: f64, p_pa: f64, branch: SaturationBranch) -> (f64, f64) {
    let (w_sat, d_w_sat_dt, _) = saturation_humidity_ratio_derivatives(t_c, p_pa, branch);
    let (w, d_w_dt) = if w_sat < SHR_MIN_HUMIDITY_RATIO {
        (SHR_MIN_HUMIDITY_RATIO, 0.0)
    } else {
        (w_sat, d_w_sat_dt)
    };
    let h = moist_air_enthalpy(t_c, w);
    let d_h_dt = (DRY_AIR_CP_KJ_PER_KG_K
        + d_w_dt * (VAPOR_LATENT_HEAT_KJ_PER_KG + VAPOR_CP_KJ_PER_KG_K * t_c)
        + w * VAPOR_CP_KJ_PER_KG_K)
        * KJ_TO_J;
    (h, d_h_dt)
}

/// Solve `h_sat(T) = h_adp` for the apparatus dew point.
///
/// The ice and liquid saturation branches meet with a small jump at the
/// `0.01 C` triple point. A target inside that jump has no exact root, so it
/// pins to the triple point; otherwise the target picks the branch whose
/// saturated-enthalpy range contains it, and the branch-exact residual is
/// solved to `1e-10 C`.
fn solve_enthalpy_adp(h_adp: f64, db_in_c: f64, p_pa: f64) -> crate::Result<f64> {
    let (h_ice_triple, _) =
        saturated_enthalpy_and_derivative(ADP_TRIPLE_POINT_C, p_pa, SaturationBranch::Ice);
    let (h_liquid_triple, _) =
        saturated_enthalpy_and_derivative(ADP_TRIPLE_POINT_C, p_pa, SaturationBranch::Liquid);
    let (gap_lo, gap_hi) = if h_ice_triple <= h_liquid_triple {
        (h_ice_triple, h_liquid_triple)
    } else {
        (h_liquid_triple, h_ice_triple)
    };
    if (gap_lo..=gap_hi).contains(&h_adp) {
        return Ok(ADP_TRIPLE_POINT_C);
    }

    let (branch, lo, hi) = if h_adp < gap_lo {
        (SaturationBranch::Ice, ADP_COLD_LIMIT_C, ADP_TRIPLE_POINT_C)
    } else {
        (SaturationBranch::Liquid, ADP_TRIPLE_POINT_C, db_in_c)
    };
    let sample = |t_c: f64| {
        let (h_sat, d_h_sat_dt) = saturated_enthalpy_and_derivative(t_c, p_pa, branch);
        ScalarSample {
            residual: h_adp - h_sat,
            derivative: -d_h_sat_dt,
        }
    };
    match safeguarded_newton(
        lo,
        hi,
        f64::midpoint(lo, hi),
        ADP_SOLVER_TOL_C,
        ADP_SOLVER_MAX_ITER,
        sample,
    ) {
        Ok(t_c) => Ok(t_c),
        // A monotone residual that shares a sign at both ends is short of the
        // target at one end: clamp to the nearer endpoint.
        Err(ScalarSolveError::NoSignChange) => {
            if sample(lo).residual > 0.0 {
                Ok(hi)
            } else {
                Ok(lo)
            }
        }
        Err(err) => Err(HaresError::Equipment(format!(
            "calculate_shr apparatus dew point solve failed: {err}"
        ))),
    }
}

/// The concave apparatus-dew-point residual `g(T)` and its derivative on one
/// saturation branch.
///
/// `g(T) = (W_in - W_sat(T)) - m_c * (T_db - T)` has a single peak where
/// `W_s'(T) = m_c`; `g' = m_c - W_s'(T)`.
fn coil_adp_residual_sample(
    w_in: f64,
    db_in_c: f64,
    m_c: f64,
    p_pa: f64,
    branch: SaturationBranch,
    t_c: f64,
) -> ScalarSample {
    let (w_sat, d_w_sat_dt, _) = saturation_humidity_ratio_derivatives(t_c, p_pa, branch);
    ScalarSample {
        residual: (w_in - w_sat) - m_c * (db_in_c - t_c),
        derivative: m_c - d_w_sat_dt,
    }
}

/// Locate the peak of `g` on `[lo, hi]`: the temperature where `W_s'(T) = m_c`,
/// or the endpoint that bounds a monotone `g`.
fn branch_peak(lo: f64, hi: f64, p_pa: f64, m_c: f64, branch: SaturationBranch) -> Option<f64> {
    let (_, d_w_sat_lo, _) = saturation_humidity_ratio_derivatives(lo, p_pa, branch);
    let (_, d_w_sat_hi, _) = saturation_humidity_ratio_derivatives(hi, p_pa, branch);
    if d_w_sat_lo >= m_c {
        return Some(lo);
    }
    if d_w_sat_hi <= m_c {
        return Some(hi);
    }
    let sample = |t_c: f64| {
        let (_, d_w_sat_dt, d2_w_sat_dt2) =
            saturation_humidity_ratio_derivatives(t_c, p_pa, branch);
        ScalarSample {
            residual: d_w_sat_dt - m_c,
            derivative: d2_w_sat_dt2,
        }
    };
    safeguarded_newton(
        lo,
        hi,
        f64::midpoint(lo, hi),
        ADP_SOLVER_TOL_C,
        ADP_SOLVER_MAX_ITER,
        sample,
    )
    .ok()
}

/// Certify and solve `g(T) = 0` on one saturation branch.
///
/// A root exists on `[lo, hi]` when the branch peak is non-negative and the
/// warm endpoint is non-positive; the certified bracket `[T_star, hi]` is then
/// polished to `1e-10 C`. `None` when the branch does not certify a root.
fn certified_adp_root(
    w_in: f64,
    db_in_c: f64,
    m_c: f64,
    p_pa: f64,
    branch: SaturationBranch,
    lo: f64,
    hi: f64,
) -> Option<f64> {
    let t_star = branch_peak(lo, hi, p_pa, m_c, branch)?;
    let g_star = coil_adp_residual_sample(w_in, db_in_c, m_c, p_pa, branch, t_star).residual;
    if g_star < 0.0 {
        return None;
    }
    let g_hi = coil_adp_residual_sample(w_in, db_in_c, m_c, p_pa, branch, hi).residual;
    if g_hi > 0.0 {
        return None;
    }
    let sample = |t_c: f64| coil_adp_residual_sample(w_in, db_in_c, m_c, p_pa, branch, t_c);
    safeguarded_newton(
        t_star,
        hi,
        f64::midpoint(t_star, hi),
        ADP_SOLVER_TOL_C,
        ADP_SOLVER_MAX_ITER,
        sample,
    )
    .ok()
}

/// Solve the coil apparatus dew point for the pole-free concave residual
/// `g(T) = (W_in - W_sat(T)) - m_c * (T_db - T) = 0`.
///
/// The liquid branch is certified first, then the ice branch. A root that
/// falls in the uncertified triple-point slit fails closed with a typed error
/// rather than guessing a branch.
fn solve_process_line_adp(w_in: f64, db_in_c: f64, m_c: f64, p_pa: f64) -> crate::Result<f64> {
    if db_in_c > ADP_TRIPLE_POINT_C
        && let Some(t_adp) = certified_adp_root(
            w_in,
            db_in_c,
            m_c,
            p_pa,
            SaturationBranch::Liquid,
            ADP_TRIPLE_POINT_C,
            db_in_c,
        )
    {
        return Ok(t_adp);
    }
    let ice_hi = db_in_c.min(ADP_TRIPLE_POINT_C);
    if let Some(t_adp) = certified_adp_root(
        w_in,
        db_in_c,
        m_c,
        p_pa,
        SaturationBranch::Ice,
        ADP_COLD_LIMIT_C,
        ice_hi,
    ) {
        return Ok(t_adp);
    }
    Err(HaresError::Equipment(format!(
        "coil_bypass_factor found no certified apparatus dew point for dry-bulb {db_in_c} C"
    )))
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
    // HARES uses the dry-air mass flow (not the moist basis), so BF is
    // 0.1536993349927509 against OCHRE's 0.163. The exact root is pinned to
    // the solver tolerance.
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_ahri_rated_shr_070() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).unwrap();
        assert!(
            (bf - 0.1536993349927509).abs() <= 1e-12,
            "BF at SHR=0.70: expected 0.1536993349927509 (dry-air basis), got {bf:.16}"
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
            (bf - 0.0407276270346796).abs() <= 1e-12,
            "BF at SHR=0.74: expected 0.0407276270346796 (dry-air basis), got {bf:.16}"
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
        assert_eq!(result.shr, 1.0);
        assert_eq!(result.adp_temp_c, T_DB);
        assert_eq!(result.bypass_factor, 1.0);
        assert_eq!(result.supply_temp_c, T_DB);
    }

    // ------------------------------------------------------------------
    // Test 6: Zero capacity → SHR = 1.0.
    // Physics: no cooling means no latent removal.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_zero_capacity_returns_one() {
        let result = calculate_shr(T_DB, W_IN, P_KPA, 0.0, FLOW_M3S, 1.0).unwrap();
        assert_eq!(result.shr, 1.0);
        assert_eq!(result.adp_temp_c, T_DB);
        assert_eq!(result.bypass_factor, 1.0);
        assert_eq!(result.supply_temp_c, T_DB);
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
    // The exact enthalpy root is 11.774253203052325 C.
    // ------------------------------------------------------------------
    #[test]
    fn adp_temperature_ahri_rated_shr_070() {
        let (_, t_adp) = bypass_factor_with_adp(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70);
        assert!(
            (t_adp - 11.774253203052325).abs() <= 1e-9,
            "T_ADP at SHR=0.70: expected 11.774253203052325 C, got {t_adp:.16} C"
        );
    }

    // ------------------------------------------------------------------
    // Test 2b: Verify ADP temperature at SHR = 0.74 via round-trip.
    // The exact enthalpy root is 12.7903272601178912 C.
    // ------------------------------------------------------------------
    #[test]
    fn adp_temperature_ahri_rated_shr_074() {
        let (_, t_adp) = bypass_factor_with_adp(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.74);
        assert!(
            (t_adp - 12.790_327_260_117_891).abs() <= 1e-9,
            "T_ADP at SHR=0.74: expected 12.7903272601178912 C, got {t_adp:.16} C"
        );
    }

    // ------------------------------------------------------------------
    // Test: a cold, sensible-heavy process line has an apparatus dew point
    // below the 0.01 C triple point, so the ice branch must certify the root.
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_solves_a_sub_freezing_apparatus_dew_point() {
        // 10 C entering air at w = 0.003 kg/kg with a high SHR drives the ADP
        // below freezing; the enthalpy bypass factor stays in range.
        let (bf, t_adp) = bypass_factor_with_adp(10.0, 0.003, P_KPA, 2_000.0, 0.3, 0.9);
        assert!(
            t_adp < ADP_TRIPLE_POINT_C,
            "the ice branch must return a sub-freezing apparatus dew point, got {t_adp:.6} C"
        );
        assert!(
            (BYPASS_FACTOR_FLOOR..=1.0).contains(&bf),
            "the bypass factor must stay in [{BYPASS_FACTOR_FLOOR}, 1.0], got {bf:.6}"
        );
    }

    // ------------------------------------------------------------------
    // Test: calculate_shr rejects a coil with no heat-exchange path. Zero Ao
    // is invalid directly; a positive Ao small enough for BF to round to one
    // must hit the equivalent bypass-factor guard before the ADP division.
    // ------------------------------------------------------------------
    #[test]
    fn calculate_shr_rejects_missing_heat_exchange_path() {
        let zero_ao = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.0);
        assert!(
            zero_ao.is_err(),
            "zero Ao must fail closed, got {zero_ao:?}"
        );

        let rounded_bf = calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, f64::MIN_POSITIVE);
        let err = rounded_bf.expect_err("BF rounded to one must fail closed");
        assert!(
            err.to_string().contains("no heat-exchange path"),
            "the failure must name the missing heat-exchange path, got {err}"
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
        // The no-flow early return precedes Ao validation and preserves the
        // complete dry-coil state even though the computed Ao is zero.
        let result = calculate_shr(T_DB, W_IN, P_KPA, Q_W, 0.0, ao).unwrap();
        assert_eq!(result.shr, 1.0);
        assert_eq!(result.adp_temp_c, T_DB);
        assert_eq!(result.bypass_factor, 1.0);
        assert_eq!(result.supply_temp_c, T_DB);
    }

    #[test]
    fn bypass_factor_zero_capacity_returns_floor() {
        let bf = coil_bypass_factor(T_DB, W_IN, P_KPA, 0.0, FLOW_M3S, 0.70).unwrap();
        assert_eq!(bf, BYPASS_FACTOR_FLOOR);
    }

    #[test]
    fn bypass_factor_supersaturated_entering_air_returns_floor() {
        let bf = coil_bypass_factor(30.0, 0.04, P_KPA, 1_000.0, 1.0, 0.70).unwrap();
        assert_eq!(bf, BYPASS_FACTOR_FLOOR);
    }

    // ------------------------------------------------------------------
    // Test: a nearly sensible process line whose enthalpy bypass factor is
    // negative. SHR = 0.9999 removes little moisture while still cooling the
    // air, so h_out falls below h_adp and the final floor clamp applies.
    // ------------------------------------------------------------------
    #[test]
    fn coil_bypass_factor_negative_enthalpy_result_uses_floor() {
        // The small humidity drop makes the process-line slope approach zero.
        // The exact apparatus dew point remains below entering dry-bulb; the
        // negative enthalpy ratio, not a near-zero d_t guard, produces the floor.
        let result = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 0.9999);
        assert!(
            result.is_ok(),
            "a nearly sensible process line must not return Err, got {:?}",
            result.err()
        );
        let bf = result.unwrap();
        assert_eq!(
            bf, BYPASS_FACTOR_FLOOR,
            "a negative enthalpy bypass factor must clamp to the floor, got {bf:.6}"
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

    #[cfg(feature = "observe")]
    #[test]
    fn adp_clamp_emits_its_diagnostic_once() {
        let capture = crate::tracing_capture::WarningCapture::new(
            "ADP exceeds entering dry-bulb - clamped to entering temperature",
        );
        let _guard = tracing::subscriber::set_default(capture.clone());
        let (db_c, w_in, p_kpa, q_w, flow_m3_s, ao) = adp_exceeds_dbt_inputs();

        let result = calculate_shr(db_c, w_in, p_kpa, q_w, flow_m3_s, ao).unwrap();

        assert_eq!(result.shr, 1.0);
        assert_eq!(capture.count(), 1, "the clamp must emit its diagnostic");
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

    // ------------------------------------------------------------------
    // Fail-closed input validation for the exact solvers.
    // ------------------------------------------------------------------

    #[test]
    fn calculate_shr_rejects_non_finite_and_out_of_range_inputs() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(calculate_shr(bad, W_IN, P_KPA, Q_W, FLOW_M3S, 1.0).is_err());
            assert!(calculate_shr(T_DB, bad, P_KPA, Q_W, FLOW_M3S, 1.0).is_err());
            assert!(calculate_shr(T_DB, W_IN, bad, Q_W, FLOW_M3S, 1.0).is_err());
            assert!(calculate_shr(T_DB, W_IN, P_KPA, bad, FLOW_M3S, 1.0).is_err());
            assert!(calculate_shr(T_DB, W_IN, P_KPA, Q_W, bad, 1.0).is_err());
            assert!(calculate_shr(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, bad).is_err());
        }
        for bad_pressure in [0.0, -1.0] {
            assert!(calculate_shr(T_DB, W_IN, bad_pressure, Q_W, FLOW_M3S, 1.0).is_err());
        }
        assert!(calculate_shr(-101.0, W_IN, P_KPA, Q_W, FLOW_M3S, 1.0).is_err());
        assert!(calculate_shr(201.0, W_IN, P_KPA, Q_W, FLOW_M3S, 1.0).is_err());
    }

    #[test]
    fn calculate_shr_rejects_entering_air_at_or_above_saturation() {
        // 101.325 kPa boils at about 100 C, so a 105 C dry-bulb has no
        // saturation humidity ratio at that pressure.
        let result = calculate_shr(105.0, W_IN, P_KPA, Q_W, FLOW_M3S, 1.0);
        assert!(
            result.is_err(),
            "entering air at or above its saturation temperature must fail closed, got {result:?}"
        );
    }

    #[test]
    fn calculate_shr_pins_the_triple_point_gap() {
        let p_pa = P_KPA * 1000.0;
        let db_in_c = 30.0;
        let (h_ice, _) =
            saturated_enthalpy_and_derivative(ADP_TRIPLE_POINT_C, p_pa, SaturationBranch::Ice);
        let (h_liquid, _) =
            saturated_enthalpy_and_derivative(ADP_TRIPLE_POINT_C, p_pa, SaturationBranch::Liquid);
        assert_ne!(
            h_ice, h_liquid,
            "fixture: the two branches must not meet exactly at the triple point"
        );
        let h_adp = 0.5 * (h_ice + h_liquid);
        let t_adp = solve_enthalpy_adp(h_adp, db_in_c, p_pa).unwrap();
        assert_eq!(
            t_adp, ADP_TRIPLE_POINT_C,
            "an enthalpy target inside the branch jump must pin to the triple point"
        );
    }

    #[test]
    fn coil_bypass_factor_rejects_non_finite_and_out_of_range_inputs() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(coil_bypass_factor(bad, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).is_err());
            assert!(coil_bypass_factor(T_DB, bad, P_KPA, Q_W, FLOW_M3S, 0.70).is_err());
            assert!(coil_bypass_factor(T_DB, W_IN, bad, Q_W, FLOW_M3S, 0.70).is_err());
            assert!(coil_bypass_factor(T_DB, W_IN, P_KPA, bad, FLOW_M3S, 0.70).is_err());
            assert!(coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, bad, 0.70).is_err());
            assert!(coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, bad).is_err());
        }
        for bad_pressure in [0.0, -1.0] {
            assert!(coil_bypass_factor(T_DB, W_IN, bad_pressure, Q_W, FLOW_M3S, 0.70).is_err());
        }
        assert!(coil_bypass_factor(-101.0, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).is_err());
        assert!(coil_bypass_factor(201.0, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70).is_err());
    }

    #[test]
    fn coil_bypass_factor_rejects_entering_air_at_or_above_saturation() {
        let result = coil_bypass_factor(105.0, W_IN, P_KPA, Q_W, FLOW_M3S, 0.70);
        assert!(
            result.is_err(),
            "entering air at or above its saturation temperature must fail closed, got {result:?}"
        );
    }

    #[test]
    fn coil_bypass_factor_rejects_a_non_positive_apparatus_dew_point_slope() {
        // An SHR above 1 inverts the process-line slope: the outlet humidity
        // ratio exceeds the entering one, so m_c = d_w / d_t is negative.
        let result = coil_bypass_factor(T_DB, W_IN, P_KPA, Q_W, FLOW_M3S, 1.5);
        let err = result.expect_err("a non-positive apparatus dew point slope must fail closed");
        assert!(
            err.to_string()
                .contains("positive apparatus-dew-point slope"),
            "the failure must name the invalid slope, got {err}"
        );
    }

    #[test]
    fn rated_shr_round_trips_across_atmospheric_pressures() {
        for p_kpa in [60.0, 80.0, P_KPA, 110.0] {
            let ao = coil_ao_factor(T_DB, W_IN, p_kpa, Q_W, FLOW_M3S, 0.70).unwrap();
            let result = calculate_shr(T_DB, W_IN, p_kpa, Q_W, FLOW_M3S, ao).unwrap();
            assert!(
                (result.shr - 0.70).abs() < 0.002,
                "SHR round trip failed at {p_kpa} kPa: got {}",
                result.shr
            );
            assert!(
                result.adp_temp_c.is_finite()
                    && result.adp_temp_c < T_DB
                    && result.supply_temp_c < T_DB,
                "invalid coil state at {p_kpa} kPa: {result:?}"
            );
        }
    }

    /// Construct a real cooling load and SHR whose outlet lies `d_t` below
    /// entering dry-bulb on the process line with slope `m_c`.
    fn cooling_load_and_shr_for_process_line(
        db_in_c: f64,
        m_c: f64,
        p_kpa: f64,
        flow_m3_s: f64,
        w_in: f64,
        d_t: f64,
    ) -> (f64, f64) {
        let latent_heat = VAPOR_LATENT_HEAT_KJ_PER_KG + VAPOR_CP_KJ_PER_KG_K * db_in_c;
        let w_out = w_in - m_c * d_t;
        let process_cp = DRY_AIR_CP_KJ_PER_KG_K + latent_heat * m_c + VAPOR_CP_KJ_PER_KG_K * w_out;
        let shr = (DRY_AIR_CP_KJ_PER_KG_K + VAPOR_CP_KJ_PER_KG_K * w_out) / process_cp;
        let mfr = calculate_mass_flow_rate(db_in_c, w_in, p_kpa, flow_m3_s);
        (mfr * KJ_TO_J * process_cp * d_t, shr)
    }

    #[test]
    fn coil_adp_solves_with_the_liquid_peak_at_its_cold_endpoint() {
        let p_pa = P_KPA * 1000.0;
        let db_in_c = 30.0;
        let expected = 20.0;
        let (w_sat, _, _) =
            saturation_humidity_ratio_derivatives(expected, p_pa, SaturationBranch::Liquid);
        let (_, d_w_sat_cold, _) = saturation_humidity_ratio_derivatives(
            ADP_TRIPLE_POINT_C,
            p_pa,
            SaturationBranch::Liquid,
        );
        let m_c = 0.5 * d_w_sat_cold;
        let w_in = w_sat + m_c * (db_in_c - expected);
        let (q_w, shr) = cooling_load_and_shr_for_process_line(db_in_c, m_c, P_KPA, 0.3, w_in, 5.0);

        let (_, actual) = bypass_factor_with_adp(db_in_c, w_in, P_KPA, q_w, 0.3, shr);

        assert!((actual - expected).abs() <= ADP_SOLVER_TOL_C);
    }

    #[test]
    fn coil_adp_solves_at_and_below_the_triple_point() {
        let p_pa = P_KPA * 1000.0;
        for db_in_c in [-10.0, 0.0, ADP_TRIPLE_POINT_C] {
            let expected = db_in_c - 5.0;
            let (w_sat, d_w_sat, _) =
                saturation_humidity_ratio_derivatives(expected, p_pa, SaturationBranch::Ice);
            // Place the known root on the warm, descending side of the
            // concave residual's peak and below entering saturation.
            let m_c = 0.5 * d_w_sat;
            let w_in = w_sat + m_c * (db_in_c - expected);
            let (q_w, shr) =
                cooling_load_and_shr_for_process_line(db_in_c, m_c, P_KPA, 0.3, w_in, 1.0);
            let (_, actual) = bypass_factor_with_adp(db_in_c, w_in, P_KPA, q_w, 0.3, shr);
            assert!(
                (actual - expected).abs() <= ADP_SOLVER_TOL_C,
                "ADP solve at entering {db_in_c} C: expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn coil_bypass_factor_fails_closed_on_the_uncertified_triple_point_slit() {
        let p_pa = P_KPA * 1000.0;
        let db_in_c = 30.0;
        let w_in = 0.010;
        let (w_ice, _, _) =
            saturation_humidity_ratio_derivatives(ADP_TRIPLE_POINT_C, p_pa, SaturationBranch::Ice);
        let (w_liquid, _, _) = saturation_humidity_ratio_derivatives(
            ADP_TRIPLE_POINT_C,
            p_pa,
            SaturationBranch::Liquid,
        );
        let m_ice = (w_in - w_ice) / (db_in_c - ADP_TRIPLE_POINT_C);
        let m_liquid = (w_in - w_liquid) / (db_in_c - ADP_TRIPLE_POINT_C);
        assert!(
            m_ice > m_liquid,
            "fixture: the ice branch must sit above the liquid branch at the triple point"
        );
        // A process-line slope inside the branch jump belongs to neither
        // branch, so the solver must fail closed rather than pin 0.01 C or
        // return the bypass floor.
        let m_c = 0.5 * (m_ice + m_liquid);
        let err = solve_process_line_adp(w_in, db_in_c, m_c, p_pa)
            .expect_err("the uncertified triple-point slit must fail closed");
        assert!(
            err.to_string().contains("no certified apparatus dew point"),
            "the slit failure must name the missing apparatus dew point, got {err}"
        );
    }
}
