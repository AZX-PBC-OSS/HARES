//! The shared mini-split fallback capacity ladder.
//!
//! A mini-split whose resolution attached no measured stage table expands a
//! bare rated capacity into a fallback ladder, driven by its declared
//! speed-control mode. The runtime equipment and the read-only stage-table
//! inspection surface both build that ladder from
//! [`mini_split_fallback_capacity_ratios`], so they cannot disagree about the
//! stages a unit runs.

use super::constants::{MSHP_COOLING_DEFAULT_STAGE_RATIOS, MSHP_DEFAULT_STAGE_RATIOS};

/// The per-stage capacity ratios of a mini-split's fallback ladder, relative
/// to its rated capacity.
///
/// The cooling table is OCHRE's shipped `MSHP Cooler` row and the heating
/// table its `MSHP Heater` row (see [`MSHP_COOLING_DEFAULT_STAGE_RATIOS`] and
/// [`MSHP_DEFAULT_STAGE_RATIOS`]). The declared speed-control mode narrows the
/// ladder: a single-stage mode keeps the rated capacity alone, a two-stage
/// mode takes the table's endpoint pair, and a continuous or undeclared mode
/// keeps the full four-stage table.
///
/// A declared minimum compressor fraction (heating only, from an HPXML
/// `MinimumCapacity`) replaces the shipped table with the even family from
/// that fraction, the same explicit override the runtime applies.
#[must_use]
pub fn mini_split_fallback_capacity_ratios(
    is_heating: bool,
    declared_stage_count: Option<u8>,
    min_compressor_fraction: Option<f64>,
) -> Vec<f64> {
    let table = if is_heating {
        &MSHP_DEFAULT_STAGE_RATIOS
    } else {
        &MSHP_COOLING_DEFAULT_STAGE_RATIOS
    };
    let n = declared_stage_count.map_or(4, usize::from);
    if n <= 1 {
        return vec![1.0];
    }
    if is_heating && let Some(min_fraction) = min_compressor_fraction {
        return (0..n)
            .map(|i| min_fraction + (1.0 - min_fraction) * i as f64 / (n - 1) as f64)
            .collect();
    }
    if n == 2 {
        return vec![table[0], table[table.len() - 1]];
    }
    table.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An undeclared or continuous mode keeps the full shipped table: the
    /// cooling and heating tables differ.
    #[test]
    fn undeclared_mode_keeps_the_full_shipped_table() {
        assert_eq!(
            mini_split_fallback_capacity_ratios(false, None, None),
            MSHP_COOLING_DEFAULT_STAGE_RATIOS.to_vec()
        );
        assert_eq!(
            mini_split_fallback_capacity_ratios(true, None, None),
            MSHP_DEFAULT_STAGE_RATIOS.to_vec()
        );
    }

    /// A two-stage declaration takes the table's endpoint pair, and a
    /// single-stage declaration keeps the rated capacity alone.
    #[test]
    fn declared_mode_narrows_the_ladder_to_its_endpoints() {
        assert_eq!(
            mini_split_fallback_capacity_ratios(false, Some(2), None),
            vec![
                MSHP_COOLING_DEFAULT_STAGE_RATIOS[0],
                MSHP_COOLING_DEFAULT_STAGE_RATIOS[3]
            ]
        );
        assert_eq!(
            mini_split_fallback_capacity_ratios(true, Some(2), None),
            vec![MSHP_DEFAULT_STAGE_RATIOS[0], MSHP_DEFAULT_STAGE_RATIOS[3]]
        );
        assert_eq!(
            mini_split_fallback_capacity_ratios(false, Some(1), None),
            vec![1.0]
        );
    }

    /// A declared minimum compressor fraction replaces the heating table with
    /// the even family from that fraction; the cooling axis ignores it.
    #[test]
    fn declared_minimum_fraction_replaces_the_heating_table() {
        assert_eq!(
            mini_split_fallback_capacity_ratios(true, None, Some(0.25)),
            vec![0.25, 0.5, 0.75, 1.0]
        );
        assert_eq!(
            mini_split_fallback_capacity_ratios(true, Some(2), Some(0.25)),
            vec![0.25, 1.0]
        );
        assert_eq!(
            mini_split_fallback_capacity_ratios(false, None, Some(0.25)),
            MSHP_COOLING_DEFAULT_STAGE_RATIOS.to_vec(),
            "the cooling ladder has no minimum-fraction override"
        );
    }
}
