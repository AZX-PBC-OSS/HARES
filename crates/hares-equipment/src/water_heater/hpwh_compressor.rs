//! HPWH compressor control logic, COP/capacity curve evaluation, and condenser heat distribution.

use serde::{Deserialize, Serialize};

/// Mutual exclusion mode between compressor and backup resistance elements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ElementHpControlMode {
    /// Compressor and backup elements cannot run simultaneously.
    ///
    /// The compressor runs while the control temperature is in the normal
    /// band above the backup threshold (`setpoint - backup_enable_offset_c`).
    /// Once it falls to or below that threshold the backup element takes over
    /// (after the compressor's minimum on-time elapses) and then latches to
    /// the setpoint, running until the call for heat clears or backup becomes
    /// disallowed. A compressor that is already running hands over only once
    /// its minimum on-time has elapsed; otherwise it holds.
    #[default]
    MutuallyExclusive,
    /// Both compressor and backup elements can operate at the same time.
    Simultaneous,
}

pub(super) const DEFAULT_DEADBAND_C: f64 = 8.166_666_667; // 14.7°F (OCHRE HPWH-specific default)
/// Default nominal HPWH COP used to scale the biquadratic COP curve when no
/// explicit COP/UEF is provided in config.
///
/// This matches the standard OCHRE HPWH default class used in parity tests.
pub const DEFAULT_RATED_COP: f64 = 3.45;
/// The heat pump compressor's rated electrical input (W_e) that scales a
/// resolved rated COP into thermal capacity.
///
/// `500 W * 3.45 = 1725 W` thermal, the OCHRE nominal input
/// (`vendors/OCHRE/ochre/Equipment/WaterHeater.py:455`). An omitted compressor
/// capacity at init uses this same 500 W.
pub const HPWH_COMPRESSOR_ELECTRICAL_INPUT_W: f64 = 500.0;
/// Default compressor thermal capacity (W) before init resolves the rated COP.
pub(super) const DEFAULT_COMPRESSOR_POWER_W: f64 =
    HPWH_COMPRESSOR_ELECTRICAL_INPUT_W * DEFAULT_RATED_COP;
pub(super) const DEFAULT_BACKUP_ELEMENT_POWER_W: f64 = 4_500.0;
/// Tank temperature below the setpoint at which MutuallyExclusive hands over
/// to the backup element.
///
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 596.
pub(super) const DEFAULT_BACKUP_ENABLE_OFFSET_C: f64 = 13.0;
/// Standard EnergyPlus/OCHRE HPWH COP biquadratic curve (GE GeoSpring class).
/// Inputs: wet-bulb temperature (°C), condenser-weighted tank temperature (°C).
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 474.
pub(super) const DEFAULT_COP_CURVE: [f64; 6] =
    [1.0132, 0.0436, 0.0000117, -0.01113, 0.00003688, -0.000498];
/// Standard EnergyPlus/OCHRE HPWH capacity curve (GE GeoSpring / A.O. Smith class).
/// Inputs: wet-bulb temperature (°C), condenser-weighted tank temperature (°C).
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 473.
pub(super) const DEFAULT_CAPACITY_CURVE: [f64; 6] =
    [0.563, 0.0437, 0.000039, 0.0055, -0.000148, -0.000145];
/// Low-power HPWH COP biquadratic curve (distinct compressor family).
/// Inputs: wet-bulb temperature (°C), condenser-weighted tank temperature (°C).
///
/// **HARES divergence from OCHRE:** OCHRE's HPXML import uses an exact-equality
/// `UEF == 4.9` sentinel tied to one specific 120V ResStock product and applies
/// these coefficients as a hard switch. HARES generalizes to a continuous
/// UEF-based compressor-class transition with smooth blending: this coefficient
/// set represents a physically-distinct low-power compressor family, not a single
/// product SKU.
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 470 (low-power COP).
pub(super) const DEFAULT_LOW_POWER_COP_CURVE: [f64; 6] =
    [1.1332, 0.063, -0.0000979, -0.00972, -0.0000214, -0.000686];
/// Low-power HPWH capacity biquadratic curve (distinct compressor family).
/// Inputs: wet-bulb temperature (°C), condenser-weighted tank temperature (°C).
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py line 469 (low-power capacity).
pub(super) const DEFAULT_LOW_POWER_CAPACITY_CURVE: [f64; 6] =
    [0.813, 0.0160, 0.000537, 0.0020319, -0.0000860, -0.0000686];
/// Evaporator inlet wet-bulb domain of the COP and capacity biquadratics.
///
/// OpenStudio-HPXML v1.12 (`waterheater.rb:961-972`) and EnergyPlus
/// (`WaterHeaterHeatPumpWrappedCondenser.idf`) both bound the inlet wet-bulb
/// axis at `(0.0, 100.0)` C: dry winter air below 5 C is evaluated at its
/// true wet bulb rather than clamped up, and hot low-power operation above
/// 45 C is evaluated rather than clamped down.
pub(super) const DEFAULT_INLET_WET_BULB_BOUNDS_C: (f64, f64) = (0.0, 100.0);
/// Tank-temperature domain of the COP and capacity biquadratics.
///
/// Widened to `(0.0, 100.0)` so a stratified post-draw tank whose condenser
/// sees sub-20 C water is evaluated at its true temperature rather than clamped
/// up to 20 C. Matches OpenStudio-HPXML v1.12 (`waterheater.rb:961-972`) and
/// EnergyPlus (`WaterHeaterHeatPumpWrappedCondenser.idf`).
pub(super) const DEFAULT_TANK_TEMP_BOUNDS_C: (f64, f64) = (0.0, 100.0);
/// The inlet wet-bulb and tank temperatures at which an opt-in normalized COP
/// curve is anchored to the rated COP.
///
/// Held fixed at the legacy `(25.0, 45.0)` conditions so widening either
/// curve domain (`DEFAULT_INLET_WET_BULB_BOUNDS_C` or
/// `DEFAULT_TANK_TEMP_BOUNDS_C`) never moves the legacy normalization.
pub(super) const LEGACY_COP_REF_WET_BULB_C: f64 = 25.0;
pub(super) const LEGACY_COP_REF_TANK_TEMP_C: f64 = 45.0;
/// First-Law minimum operable compressor COP.
///
/// Evaporator heat extraction is
/// `Q_evap = Q_cond - W_comp = Q_cond * (1 - 1 / COP)`. Below `COP = 1.0`,
/// `Q_evap < 0`: the cooling evaporator would inject heat and moisture into
/// the surrounding zone while drawing more electricity than a 100%-efficient
/// resistance element, and `capacity / cop` diverges as `cop -> 0+`.
pub(super) const MIN_OPERABLE_COP: f64 = 1.0;
/// OCHRE-compatible ambient temperature lockout range (°C) -- standard HPWH.
///
/// Source values in Fahrenheit: lower = 45°F, upper = 110°F.
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py lines 614-616.
/// Conversion formula: (°F − 32) × 5/9. These are const expressions, not
/// function calls, so they evaluate at compile time.
// 45°F → (45 - 32) × 5/9 = 7.222...°C
pub(super) const DEFAULT_MIN_AMBIENT_TEMP_C: f64 = (45.0 - 32.0) * 5.0 / 9.0;
// 110°F → (110 - 32) × 5/9 = 43.333...°C
pub(super) const DEFAULT_MAX_AMBIENT_TEMP_C: f64 = (110.0 - 32.0) * 5.0 / 9.0;
/// Widened ambient temperature lockout range (°C) for low-power HPWH.
///
/// Source values in Fahrenheit: lower = 37°F, upper = 145°F.
/// Source: vendors/OCHRE/ochre/Equipment/WaterHeater.py lines 612-613.
// 37°F → (37 - 32) × 5/9 = 2.777...°C
pub(super) const DEFAULT_LOW_POWER_MIN_AMBIENT_TEMP_C: f64 = (37.0 - 32.0) * 5.0 / 9.0;
// 145°F → (145 - 32) × 5/9 = 62.777...°C
pub(super) const DEFAULT_LOW_POWER_MAX_AMBIENT_TEMP_C: f64 = (145.0 - 32.0) * 5.0 / 9.0;
/// Sensible heat ratio of zone-air cooling from evaporator (OCHRE WH.py:671-674).
pub(super) const DEFAULT_SHR: f64 = 0.88;
/// Fraction of compressor waste heat that exits the building envelope.
pub(super) const DEFAULT_LOST_HEAT_FRACTION: f64 = 0.0;
/// Evaporator fan power (W); added to electrical consumption when compressor runs.
pub(super) const DEFAULT_FAN_POWER_W: f64 = 35.0;
/// Standby parasitic power (W); drawn when compressor is off.
/// OCHRE WaterHeater.py:457: `HPWH Parasitics (W)` default 1 W.
pub(super) const DEFAULT_PARASITIC_POWER_W: f64 = 1.0;
/// Resistance backup element efficiency (fraction). Default 1.0 = 100% electric→heat.
pub(super) const DEFAULT_BACKUP_EFFICIENCY: f64 = 1.0;
/// Minimum compressor on-time (s) before an Off transition is allowed.
pub(super) const DEFAULT_MIN_ON_TIME_S: f64 = 600.0;
/// OCHRE condenser heat distribution weights for 12-node tanks.
/// Indices map to tank nodes 0-11 (top=0, bottom=11).
/// Values: [0, 0, 0, 0, 0, 5, 10, 15, 20, 25, 30, 5] / 110.
pub(super) const OCHRE_12NODE_CONDENSER_WEIGHTS: [f64; 12] = [
    0.0, 0.0, 0.0, 0.0, 0.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 5.0,
];

/// Fill `scratch` with the `(node, power_w)` injection list from normalized
/// condenser weights and total heat, reusing the caller's buffer so a
/// steady-state step allocates nothing.
///
/// `weights` are the normalized shares from `condenser_layout`, apportioned
/// directly. If the weight sum is not positive (an empty or degenerate layout)
/// the heat is concentrated at the bottom (last) node.
pub(super) fn fill_heat_injections(
    scratch: &mut Vec<(usize, f64)>,
    weights: &[f64],
    q_w: f64,
    n_nodes: usize,
) {
    scratch.clear();
    if q_w == 0.0 {
        return;
    }
    if weights.iter().sum::<f64>() <= 0.0 {
        scratch.push((n_nodes.saturating_sub(1), q_w));
        return;
    }
    scratch.extend(
        weights
            .iter()
            .enumerate()
            .filter(|&(node, &w)| w > 0.0 && node < n_nodes)
            .map(|(node, &w)| (node, q_w * w)),
    );
}

/// Condenser-weighted tank temperature: the mean node temperature weighted by
/// the condenser's normalized heat-injection shares, the temperature the
/// condenser actually sees.
///
/// Pure and allocation-free, so the hot step calls it directly. `weights` are
/// the normalized shares from `condenser_layout`; an empty or degenerate
/// layout returns 0.0.
pub(super) fn condenser_weighted_tank_temp(node_temps: &[f64], weights: &[f64]) -> f64 {
    if weights.iter().sum::<f64>() <= 0.0 {
        return 0.0;
    }
    node_temps
        .iter()
        .zip(weights.iter())
        .map(|(temp, weight)| temp * weight)
        .sum()
}

/// Default condenser heat distribution weights for a tank with `n_nodes`
/// nodes, top-down (index 0 = hot top, `n_nodes - 1` = cold bottom).
///
/// Weights are returned unnormalized (the projected layouts sum to 110);
/// `condenser_layout` normalizes them once at init.
///
/// `OCHRE_12NODE_CONDENSER_WEIGHTS` is the sole reference calibration. Every
/// layout except the exact one- and two-node splits projects it by top-down
/// interval overlap, so a coarser tank preserves the calibration's heat
/// centroid and the 12-to-6 coarsening identity (each coarse weight is the sum
/// of the two fine weights it covers).
pub(super) fn default_condenser_weights(n_nodes: usize) -> Vec<f64> {
    match n_nodes {
        0 => Vec::new(),
        1 => vec![1.0],
        // Exact two-node split: all condenser heat enters the lower node.
        2 => vec![0.0, 1.0],
        12 => OCHRE_12NODE_CONDENSER_WEIGHTS.to_vec(),
        n => {
            // The overlap is accumulated in integer units of 1/(12*N), so the
            // common layouts land on exact values (the 6-node layout is exactly
            // the 12-to-6 coarsening) instead of a floating-point near-miss.
            let mut weights = vec![0.0_f64; n];
            for (i, weight) in weights.iter_mut().enumerate() {
                let mut numerator = 0_u64;
                for (j, &r) in OCHRE_12NODE_CONDENSER_WEIGHTS.iter().enumerate() {
                    let lo = (i * 12).max(j * n);
                    let hi = ((i + 1) * 12).min((j + 1) * n);
                    let overlap_units = hi.saturating_sub(lo) as u64;
                    numerator += r as u64 * overlap_units;
                }
                *weight = numerator as f64 / n as f64;
            }
            weights
        }
    }
}
