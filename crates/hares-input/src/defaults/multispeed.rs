//! HVAC multispeed rating-axis resolution and CSV loading.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use hares_types::parse_trimmed_f64;

use hares_physics::constants::BTU_PER_HR_PER_W;

use crate::schedule::PhysicalLineIndex;

use super::{
    DefaultsError, DefaultsInputLog, Swap, csv_error_reason, is_swapped, log_used,
    normalize_equipment_key, read_defaults_file,
};
use crate::hvac_rating::{
    HVAC_MULTISPEED_EXACT_TOL, HvacMultispeedParameters, HvacRating, HvacRatingKind,
    MultispeedResolveError, RatingMatch,
};

/// The load-time sorted family index over the multispeed rows.
///
/// Keyed by `(normalized equipment name, rating kind, stage count)`, each
/// entry lists the row indices of that family sorted ascending by
/// `efficiency_value` (`f64::total_cmp`). The shipped CSV carries families in
/// input order rather than efficiency order (for example the 2-speed
/// `ASHP Heater` rows), so the sort is what makes `partition_point` valid.
#[derive(Debug, Clone, Default)]
pub(super) struct HvacMultispeedIndex {
    /// `equipment key -> (rating kind, stage count) -> sorted row indices`.
    /// The outer key is a `String` so a lookup borrows the caller's key as
    /// `&str` without allocating a composite key.
    families: HashMap<String, HashMap<(HvacRatingKind, usize), Vec<usize>>>,
}

impl HvacMultispeedIndex {
    /// Build the index from validated rows.
    pub(super) fn build(rows: &[HvacMultispeedParameters]) -> Self {
        let mut families: HashMap<String, HashMap<(HvacRatingKind, usize), Vec<usize>>> =
            HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            families
                .entry(normalize_equipment_key(&row.hvac_name))
                .or_default()
                .entry((row.efficiency_kind, row.number_of_speeds))
                .or_default()
                .push(idx);
        }
        for stage_map in families.values_mut() {
            for indices in stage_map.values_mut() {
                indices.sort_by(|&a, &b| {
                    rows[a]
                        .efficiency_value
                        .total_cmp(&rows[b].efficiency_value)
                });
            }
        }
        Self { families }
    }

    /// The sorted row indices of one family, when present.
    pub(super) fn family(
        &self,
        equipment_key: &str,
        kind: HvacRatingKind,
        speeds: usize,
    ) -> Option<&[usize]> {
        self.families
            .get(equipment_key)?
            .get(&(kind, speeds))
            .map(Vec::as_slice)
    }

    /// The smallest available stage count strictly greater than `speeds` for
    /// the same equipment and rating kind, when one exists.
    pub(super) fn smallest_larger_family(
        &self,
        equipment_key: &str,
        kind: HvacRatingKind,
        speeds: usize,
    ) -> Option<usize> {
        self.families
            .get(equipment_key)?
            .keys()
            .filter(|(k, m)| *k == kind && *m > speeds)
            .map(|(_, m)| *m)
            .min()
    }

    /// A conservative estimate of the bytes retained by the family index.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub(super) fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, hash_map_bytes, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, hash_map_bytes(&self.families));
        for (key, stage_map) in &self.families {
            bytes = add(bytes, string_bytes(key));
            bytes = add(bytes, hash_map_bytes(stage_map));
            for indices in stage_map.values() {
                bytes = add(bytes, vec_bytes(indices));
            }
        }
        bytes
    }

    /// The rating kinds and stage counts the store carries for an equipment,
    /// sorted and deduplicated.
    pub(super) fn available(&self, equipment_key: &str) -> (Vec<HvacRatingKind>, Vec<usize>) {
        let Some(stage_map) = self.families.get(equipment_key) else {
            return (Vec::new(), Vec::new());
        };
        let mut kinds: Vec<HvacRatingKind> = stage_map.keys().map(|(k, _)| *k).collect();
        // Sort by the canonical spelling so the operator-facing order is
        // stable and alphabetical rather than following variant declaration.
        kinds.sort_by_key(|kind| kind.as_str());
        kinds.dedup();
        let mut speeds: Vec<usize> = stage_map.keys().map(|(_, m)| *m).collect();
        speeds.sort_unstable();
        speeds.dedup();
        (kinds, speeds)
    }
}

/// The source stage indices selected when a family with `source_speeds`
/// stages is downsampled to `target_speeds`: `round(k * (m - 1) / (n - 1))`,
/// which preserves both endpoints and therefore the source top-capacity
/// ratio.
pub(super) fn downsample_indices(source_speeds: usize, target_speeds: usize) -> Vec<usize> {
    debug_assert!(target_speeds >= 2 && source_speeds > target_speeds);
    (0..target_speeds)
        .map(|k| {
            let numerator = (k * (source_speeds - 1)) as f64;
            let index = numerator / (target_speeds - 1) as f64;
            index.round() as usize
        })
        .collect()
}

/// Select `indices` from a per-stage vector, dropping any index the source
/// vector does not carry.
pub(super) fn pick_stages(values: &[f64], indices: &[usize]) -> Vec<f64> {
    indices
        .iter()
        .filter_map(|&i| values.get(i).copied())
        .collect()
}

/// Interpolate two equal-length per-stage vectors.
fn interpolate_stage_values(lower: &[f64], upper: &[f64], t: f64) -> Vec<f64> {
    lower
        .iter()
        .zip(upper)
        .map(|(&a, &b)| if a == b { a } else { (1.0 - t) * a + t * b })
        .collect()
}

/// Resolve one family's efficiency axis at `value`.
///
/// Returns the stage row (borrowed on an exact anchor hit, owned otherwise),
/// how the rating was obtained, and whether the interpolation brackets'
/// airflow ratios disagreed. The `indices` are the family's row indices
/// sorted ascending by `efficiency_value`.
pub(super) fn resolve_multispeed_rating_axis<'a>(
    rows: &'a [HvacMultispeedParameters],
    indices: &[usize],
    kind: HvacRatingKind,
    value: f64,
    source_speeds: usize,
) -> Result<(Cow<'a, HvacMultispeedParameters>, RatingMatch, bool), MultispeedResolveError> {
    // `indices` is sorted ascending, so the predicate is monotonic and
    // `partition_point` gives the first anchor not below `value`.
    let pos = indices.partition_point(|&i| rows[i].efficiency_value < value);
    // The nearest anchors are `pos` and `pos - 1`; a value just above an
    // anchor lands on the next one, so both sides must be checked for an
    // exact hit. Anchors are unique within the tolerance, so at most one
    // matches.
    if pos < indices.len()
        && (rows[indices[pos]].efficiency_value - value).abs() <= HVAC_MULTISPEED_EXACT_TOL
    {
        return Ok((
            Cow::Borrowed(&rows[indices[pos]]),
            RatingMatch::Exact,
            false,
        ));
    }
    if pos > 0
        && (rows[indices[pos - 1]].efficiency_value - value).abs() <= HVAC_MULTISPEED_EXACT_TOL
    {
        return Ok((
            Cow::Borrowed(&rows[indices[pos - 1]]),
            RatingMatch::Exact,
            false,
        ));
    }

    if pos == 0 {
        return Ok(extrapolate_multispeed_axis(
            &rows[indices[0]],
            kind,
            value,
            source_speeds,
        ));
    }
    if pos == indices.len() {
        return Ok(extrapolate_multispeed_axis(
            &rows[indices[indices.len() - 1]],
            kind,
            value,
            source_speeds,
        ));
    }

    let lower = &rows[indices[pos - 1]];
    let upper = &rows[indices[pos]];
    if lower.capacity_ratios.len() != upper.capacity_ratios.len()
        || lower.cops.len() != upper.cops.len()
        || lower.shrs.len() != upper.shrs.len()
        || lower
            .capacity_ratios
            .iter()
            .zip(&upper.capacity_ratios)
            .any(|(a, b)| (a - b).abs() > HVAC_MULTISPEED_EXACT_TOL)
    {
        return Err(MultispeedResolveError::IncompatibleBracketShape);
    }

    let span = upper.efficiency_value - lower.efficiency_value;
    let t = if span == 0.0 {
        0.0
    } else {
        (value - lower.efficiency_value) / span
    };
    let cops = interpolate_stage_values(&lower.cops, &upper.cops, t);
    let shrs = interpolate_stage_values(&lower.shrs, &upper.shrs, t);
    let airflow_mismatch = lower.airflow_ratios.len() != upper.airflow_ratios.len()
        || lower
            .airflow_ratios
            .iter()
            .zip(&upper.airflow_ratios)
            .any(|(a, b)| (a - b).abs() > HVAC_MULTISPEED_EXACT_TOL);

    let row = HvacMultispeedParameters {
        hvac_name: lower.hvac_name.clone(),
        efficiency_kind: kind,
        efficiency_value: value,
        number_of_speeds: source_speeds,
        capacity_ratios: lower.capacity_ratios.clone(),
        airflow_ratios: lower.airflow_ratios.clone(),
        cops,
        shrs,
    };
    let rating = RatingMatch::Interpolated {
        lower: HvacRating::new(kind, lower.efficiency_value),
        upper: HvacRating::new(kind, upper.efficiency_value),
        fraction: t,
    };
    Ok((Cow::Owned(row), rating, airflow_mismatch))
}

/// Extrapolate one family's boundary anchor to `value` proportionally,
/// holding the capacity ratios, airflow ratios, and SHRs at the anchor and
/// clamping the scaled COPs to the metric's physical bounds.
fn extrapolate_multispeed_axis<'a>(
    anchor: &'a HvacMultispeedParameters,
    kind: HvacRatingKind,
    value: f64,
    source_speeds: usize,
) -> (Cow<'a, HvacMultispeedParameters>, RatingMatch, bool) {
    // Lower kW/ton means higher efficiency (higher COP); every other rating
    // kind is higher-is-better.
    let factor = if kind == HvacRatingKind::KwPerTon {
        anchor.efficiency_value / value
    } else {
        value / anchor.efficiency_value
    };
    let (min, max) = kind.extrapolation_bounds();
    let mut clamped = false;
    let cops = anchor
        .cops
        .iter()
        .map(|&cop| {
            let raw = cop * factor;
            let bounded = raw.clamp(min, max);
            if bounded != raw {
                clamped = true;
            }
            bounded
        })
        .collect();
    let row = HvacMultispeedParameters {
        hvac_name: anchor.hvac_name.clone(),
        efficiency_kind: kind,
        efficiency_value: value,
        number_of_speeds: source_speeds,
        capacity_ratios: anchor.capacity_ratios.clone(),
        airflow_ratios: anchor.airflow_ratios.clone(),
        cops,
        shrs: anchor.shrs.clone(),
    };
    let rating = RatingMatch::Extrapolated {
        anchor: HvacRating::new(kind, anchor.efficiency_value),
        clamped,
    };
    (Cow::Owned(row), rating, false)
}

/// Load multispeed HVAC parameters from `defaults/HVAC Multispeed Parameters.csv`.
///
/// The file is required: a missing or unreadable file is a
/// [`DefaultsError::MissingFile`] naming the path: a failed multispeed
/// resolution would otherwise run single-speed curves for a multispeed
/// system.
pub(super) fn load_hvac_multispeed_csv(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<Vec<HvacMultispeedParameters>, DefaultsError> {
    const MAX_HVAC_STAGES: usize = 4;

    if !is_swapped(path, swap) && !path.exists() {
        return Err(DefaultsError::MissingFile(path.to_path_buf()));
    }

    log_used(base, log, path, swap);

    let content = read_defaults_file(path, swap)?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::Reader::from_reader(content.as_bytes());

    let mut rows = Vec::new();
    for (row_idx, rec) in rdr.deserialize::<HashMap<String, String>>().enumerate() {
        let record = rec.map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?;

        let hvac_name = record
            .get("HVAC Name")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if hvac_name.is_empty() {
            tracing::warn!(
                path = %path.display(),
                record = row_idx + 1,
                "skipping multispeed CSV row with missing or empty 'HVAC Name' column",
            );
            continue;
        }

        let speeds = match record.get("Number of Speeds").map(|s| s.trim()) {
            None | Some("") => 1,
            Some(raw) => raw
                .parse::<usize>()
                .map_err(|_| DefaultsError::InvalidMultispeedRow {
                    path: path.to_path_buf(),
                    reason: format!(
                        "row {} ({hvac_name}) has invalid Number of Speeds '{raw}'; \
                         expected an integer from 1 to {MAX_HVAC_STAGES}",
                        row_idx + 1,
                    ),
                })?,
        };
        if !(1..=MAX_HVAC_STAGES).contains(&speeds) {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "row {} ({hvac_name}) has Number of Speeds {speeds}; \
                     expected an integer from 1 to {MAX_HVAC_STAGES}",
                    row_idx + 1,
                ),
            });
        }

        let (efficiency_value, efficiency_label) = parse_efficiency_cell(
            record
                .get("HVAC Efficiency")
                .map(String::as_str)
                .unwrap_or(""),
        );
        let Some(efficiency_kind) = efficiency_label else {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "row {} ({hvac_name}) states an unrecognized efficiency kind",
                    row_idx + 1,
                ),
            });
        };

        // SHR is optional, but a present malformed value must not become an
        // absent value and silently select the equipment's derived default.
        for stage in 1..=speeds {
            let field = format!("SHR {stage}");
            if let Some(raw) = record.get(&field)
                && !raw.trim().is_empty()
                && parse_trimmed_f64(raw.trim()).is_none()
            {
                return Err(DefaultsError::InvalidMultispeedRow {
                    path: path.to_path_buf(),
                    reason: format!(
                        "row {} ({hvac_name}) has invalid {field} '{raw}'; expected a number",
                        row_idx + 1,
                    ),
                });
            }
        }

        let (capacity_ratios, airflow_ratios, cops, shrs) =
            parse_multispeed_stage_values(&record, speeds);

        let row = HvacMultispeedParameters {
            hvac_name,
            efficiency_kind,
            efficiency_value,
            number_of_speeds: speeds,
            capacity_ratios,
            airflow_ratios,
            cops,
            shrs,
        };
        validate_multispeed_row(path, row_idx + 1, &row)?;

        // Validate that the rated-speed COP is not anomalously low relative to the
        // SEER/EER-derived expectation.  HSPF→COP involves regional climate factors
        // and AFUE is a percentage, so this check is restricted to SEER and EER
        // entries where COP ≈ efficiency_value / BTU_PER_HR_PER_W.
        // EnergyPlus StandardRatings.hh:71 defines ConvFromSIToIP = 3.412141633.
        if matches!(
            row.efficiency_kind,
            HvacRatingKind::Seer | HvacRatingKind::Eer
        ) && let Some(&last_cop) = row.cops.last()
        {
            let expected = row.efficiency_value / BTU_PER_HR_PER_W;
            let deviation = (last_cop - expected).abs() / expected;
            if deviation > 0.30 {
                tracing::warn!(
                    hvac_name = %row.hvac_name,
                    efficiency_kind = row.efficiency_kind.as_str(),
                    efficiency_value = row.efficiency_value,
                    last_cop,
                    expected_cop = expected,
                    deviation_pct = deviation * 100.0,
                    "CSV row rated-speed COP deviates from SEER/EER-derived \
                         expectation by {:.1}% (>30%); values may be erroneous",
                    deviation * 100.0,
                );
            }
        }

        rows.push(row);
    }

    validate_multispeed_families(path, &rows)?;

    // Invariant: for equipment rows with the same name, speed count, and
    // efficiency kind, COP at each speed should increase with the efficiency
    // rating. A reversal indicates a data entry error where COPs from a
    // lower-efficiency unit were copied to a higher-rated row. The check
    // uses a 1% tolerance for floating-point rounding, comparing against the
    // proportional COP expected from the HSPF ratio; it runs as a unit test
    // over the shipped multispeed CSV (`hspf_cop_monotone_in_shipped_csv`).

    if rows.is_empty() {
        tracing::warn!(
            path = %path.display(),
            "HVAC multispeed CSV file exists but produced no valid rows; \
             multispeed parameter lookup unavailable",
        );
        #[cfg(feature = "observe")]
        tracing::info!(
            target: "observe",
            column = "multispeed_csv_empty",
            path = %path.display(),
            multispeed_csv_empty = true,
            "multispeed CSV parsed but produced no valid rows",
        );
    }

    Ok(rows)
}

fn parse_multispeed_stage_values(
    record: &HashMap<String, String>,
    stage_limit: usize,
) -> (Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut capacity_ratios = Vec::new();
    let mut airflow_ratios = Vec::new();
    let mut cops = Vec::new();
    let mut shrs = Vec::new();

    for stage in 1..=stage_limit {
        let cap = parse_optional_f64(record.get(&format!("Capacity Ratio {stage}")));
        let flow = parse_optional_f64(record.get(&format!("Air Flow Ratio {stage}")));
        let cop = parse_optional_f64(record.get(&format!("COP {stage}")));
        let shr = parse_optional_f64(record.get(&format!("SHR {stage}")));

        if let (Some(cap), Some(flow), Some(cop)) = (cap, flow, cop) {
            capacity_ratios.push(cap);
            airflow_ratios.push(flow);
            cops.push(cop);
            if let Some(shr) = shr {
                shrs.push(shr);
            }
        }
    }

    (capacity_ratios, airflow_ratios, cops, shrs)
}

fn parse_optional_f64(raw: Option<&String>) -> Option<f64> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            parse_trimmed_f64(trimmed)
        }
    })
}

fn parse_efficiency_cell(raw: &str) -> (f64, Option<HvacRatingKind>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (0.0, Some(HvacRatingKind::Seer));
    }

    let mut parts = trimmed.split_whitespace();
    let value = parts.next().and_then(parse_trimmed_f64).unwrap_or(0.0);
    let kind = HvacRatingKind::from_label(parts.next().unwrap_or("SEER"));
    (value, kind)
}

/// Reject a multispeed row whose values are not physically meaningful.
///
/// A malformed row would silently produce a stage table with a negative
/// capacity, a zero or non-finite COP, or an out-of-range SHR, so the load
/// fails naming the row rather than resolving with it.
fn validate_multispeed_row(
    path: &Path,
    row_number: usize,
    row: &HvacMultispeedParameters,
) -> Result<(), DefaultsError> {
    let invalid = |reason: String| DefaultsError::InvalidMultispeedRow {
        path: path.to_path_buf(),
        reason: format!(
            "row {row_number} ({}, {}): {reason}",
            row.hvac_name,
            row.efficiency_kind.as_str()
        ),
    };
    let speeds = row.number_of_speeds;
    if row.capacity_ratios.len() != speeds
        || row.airflow_ratios.len() != speeds
        || row.cops.len() != speeds
        || (!row.shrs.is_empty() && row.shrs.len() != speeds)
    {
        return Err(invalid(format!(
            "declares {speeds} speeds, but capacity/airflow/COP/SHR stage counts are \
             {}/{}/{}/{}; every stage must be complete (SHR may be empty)",
            row.capacity_ratios.len(),
            row.airflow_ratios.len(),
            row.cops.len(),
            row.shrs.len()
        )));
    }
    if !row.efficiency_value.is_finite() || row.efficiency_value <= 0.0 {
        return Err(invalid(format!(
            "efficiency value {} must be finite and positive",
            row.efficiency_value
        )));
    }
    if let Some(&bad) = row
        .capacity_ratios
        .iter()
        .find(|c| !c.is_finite() || **c <= 0.0)
    {
        return Err(invalid(format!(
            "capacity ratio {bad} must be finite and positive"
        )));
    }
    if let Some(&bad) = row.cops.iter().find(|c| !c.is_finite() || **c <= 0.0) {
        return Err(invalid(format!("COP {bad} must be finite and positive")));
    }
    if let Some(&bad) = row
        .shrs
        .iter()
        .find(|s| !s.is_finite() || **s <= 0.0 || **s > 1.0)
    {
        return Err(invalid(format!(
            "SHR {bad} must be finite and within (0, 1]"
        )));
    }
    Ok(())
}

/// Reject duplicate efficiency anchors within one
/// `(equipment, rating kind, stage count)` family.
///
/// Two anchors within [`HVAC_MULTISPEED_EXACT_TOL`] make the family's
/// efficiency axis ambiguous, so the load fails rather than resolving to
/// whichever anchor the sort happened to place first.
fn validate_multispeed_families(
    path: &Path,
    rows: &[HvacMultispeedParameters],
) -> Result<(), DefaultsError> {
    let mut families: BTreeMap<(String, HvacRatingKind, usize), Vec<f64>> = BTreeMap::new();
    for row in rows {
        families
            .entry((
                normalize_equipment_key(&row.hvac_name),
                row.efficiency_kind,
                row.number_of_speeds,
            ))
            .or_default()
            .push(row.efficiency_value);
    }
    for ((equipment, kind, speeds), mut values) in families {
        values.sort_by(f64::total_cmp);
        if let Some(window) = values
            .windows(2)
            .find(|w| w[1] - w[0] <= HVAC_MULTISPEED_EXACT_TOL)
        {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "family '{equipment}' {} {speeds}-speed has duplicate efficiency anchors \
                     {} and {}",
                    kind.as_str(),
                    window[0],
                    window[1],
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
fn check_hspf_cop_monotonicity(rows: &[HvacMultispeedParameters]) -> Vec<(String, usize)> {
    // Group rows by (hvac_name, number_of_speeds, efficiency_kind) and
    // validate that COPs at each speed are monotonically increasing with
    // the efficiency rating. A COP that is lower for a higher-rated unit
    // than for a lower-rated unit signals a data entry error.
    use std::collections::HashMap;

    let mut findings = Vec::new();
    let mut groups: HashMap<(String, usize, HvacRatingKind), Vec<&HvacMultispeedParameters>> =
        HashMap::new();
    for row in rows {
        let key = (
            normalize_equipment_key(&row.hvac_name),
            row.number_of_speeds,
            row.efficiency_kind,
        );
        groups.entry(key).or_default().push(row);
    }

    for group in groups.values() {
        if group.len() < 2 {
            continue;
        }
        // Sort by efficiency rating ascending.
        let mut sorted: Vec<&&HvacMultispeedParameters> = group.iter().collect();
        sorted.sort_by(|a, b| {
            a.efficiency_value
                .partial_cmp(&b.efficiency_value)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let n_stages = sorted[0].cops.len();
        for stage in 0..n_stages {
            for i in 1..sorted.len() {
                let cop_prev = sorted[i - 1].cops[stage];
                let cop_curr = sorted[i].cops[stage];
                let eff_prev = sorted[i - 1].efficiency_value;
                let eff_curr = sorted[i].efficiency_value;

                // Compare against proportional COP expected from the HSPF ratio.
                // 1% tolerance accounts for floating-point rounding only.
                let expected_cop = cop_prev * (eff_curr / eff_prev);
                if cop_curr < expected_cop * 0.99 {
                    let stage_num = stage + 1;
                    findings.push((sorted[i].hvac_name.clone(), stage_num));
                }
            }
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::DefaultsStore;
    use crate::defaults::test_support::*;
    use crate::hvac_rating::MultispeedQuery;

    #[test]
    fn multispeed_lookup_loads_capacity_cop_and_shr_arrays() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 1,SHR 2\n\
ASHP Cooler,16.0 SEER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,0.71597,0.72878\n",
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let row = store
            .resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Cooler",
                kind: HvacRatingKind::Seer,
                value: 16.0,
                speeds: 2,
            })
            .expect("multispeed row")
            .row;
        assert_eq!(row.capacity_ratios, vec![0.72, 1.0]);
        assert_eq!(row.cops, vec![4.33748, 3.99889]);
        assert_eq!(row.shrs, vec![0.71597, 0.72878]);
    }

    #[test]
    fn multispeed_available_kinds_are_sorted_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,Capacity Ratio 3,Air Flow Ratio 3,COP 3,Capacity Ratio 4,Air Flow Ratio 4,COP 4\n\
ASHP Cooler,16.0 SEER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,,,,,,\n\
ASHP Cooler,17.0 SEER,2,0.72,0.86,4.64342,1.0,1.0,4.29226,,,,,,\n\
ASHP Cooler,16.0 EER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,,,,,,\n\
ASHP Cooler,20.0 SEER,4,0.36,0.42,4.5,0.51,0.60,4.4,0.67,0.80,4.3,1.0,1.0,4.2\n\
ASHP Heater,9.0 HSPF,2,0.72,0.86,4.3,1.0,1.0,4.0,,,,,,\n",
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert_eq!(
            store.hvac_multispeed_available_kinds("ASHP Cooler"),
            vec![HvacRatingKind::Eer, HvacRatingKind::Seer],
            "kinds are sorted and deduplicated across the equipment's families"
        );
        assert_eq!(
            store.hvac_multispeed_available_kinds("ASHP Heater"),
            vec![HvacRatingKind::Hspf]
        );
        assert!(
            store
                .hvac_multispeed_available_kinds("Gas Furnace")
                .is_empty(),
            "an equipment with no rows has no kinds"
        );
        assert!(
            store.hvac_multispeed_has_data(),
            "a store with rows has multi-speed data"
        );
        assert!(
            !DefaultsStore::empty().hvac_multispeed_has_data(),
            "the empty store has no multi-speed data"
        );
    }

    #[test]
    fn missing_multispeed_csv_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        // The multispeed CSV removed: the sub-table the loader reads is
        // required, so the load fails naming the file. There is no relaxed
        // mode: the loader has one behaviour, the strict one.
        std::fs::remove_file(dir.path().join("HVAC Multispeed Parameters.csv")).unwrap();
        let err = DefaultsStore::load(dir.path()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("HVAC Multispeed Parameters.csv"),
            "the error must name the missing multispeed file, got: {message}"
        );
    }

    #[test]
    fn multispeed_csv_header_only_produces_empty_result() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        // Header row only — no data rows, so all rows are skipped.
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1\n",
        )
        .unwrap();
        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert!(
            store.hvac_multispeed.is_empty(),
            "multispeed vec should be empty when CSV has only headers"
        );
        assert_eq!(
            store.resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Cooler",
                kind: HvacRatingKind::Seer,
                value: 16.0,
                speeds: 2,
            }),
            Err(MultispeedResolveError::NoFamily {
                available_kinds: Vec::new(),
                available_speeds: Vec::new(),
            }),
            "the empty table has no family to resolve"
        );
    }

    /// A structurally malformed multispeed row names its physical 1-based
    /// line on CRLF input, while a validation failure keeps the loader's
    /// logical data-row numbering (the first data row is `row 1` whatever
    /// its physical line).
    #[test]
    fn multispeed_csv_reports_physical_parser_rows_and_logical_validation_rows() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        // Physical parser error: header line 1, valid row line 2, blank
        // line 3, structurally malformed row line 4.
        let malformed_path = base.join("malformed_multispeed.csv");
        std::fs::write(
            &malformed_path,
            concat!(
                "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\r\n",
                "ASHP Cooler,16.0 SEER,1,0.72,0.86,4.33748\r\n",
                "\r\n",
                "Bad Row,16.0 SEER\r\n",
            ),
        )
        .unwrap();
        let err =
            load_hvac_multispeed_csv(base, &mut DefaultsInputLog::new(), &malformed_path, None)
                .expect_err("a structurally malformed row must fail the load");
        let reason = match err {
            DefaultsError::MalformedToml { reason, .. } => reason,
            other => panic!("expected MalformedToml, got: {other:?}"),
        };
        assert!(
            reason.contains("row 4"),
            "the malformed row is physical line 4, got: {reason}"
        );
        assert!(
            reason.contains("expected 6 columns, found 2"),
            "the structured cause must be preserved, got: {reason}"
        );

        // Validation error: the first data row sits on physical line 3
        // behind a blank line, yet keeps its logical `row 1` label.
        let validation_path = base.join("validation_multispeed.csv");
        std::fs::write(
            &validation_path,
            concat!(
                "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\r\n",
                "\r\n",
                "ASHP Cooler,16.0 SEER,not_a_number,0.72,0.86,4.33748\r\n",
            ),
        )
        .unwrap();
        let err =
            load_hvac_multispeed_csv(base, &mut DefaultsInputLog::new(), &validation_path, None)
                .expect_err("an invalid Number of Speeds must fail the load");
        let reason = match err {
            DefaultsError::InvalidMultispeedRow { reason, .. } => reason,
            other => panic!("expected InvalidMultispeedRow, got: {other:?}"),
        };
        assert!(
            reason.contains("row 1 (ASHP Cooler)"),
            "validation rows stay logical (data row 1, physical line 3), got: {reason}"
        );
    }

    /// COP at every speed must increase with the efficiency rating across
    /// the shipped multispeed CSV (the runtime check moved here: the data
    /// is static, shipped with the repository).
    ///
    /// The shipped inverter-driven mini-split part-load curves and the
    /// fixed-speed AC's top SEER bin are measured curves, not rating-scaled,
    /// so they legitimately deviate from proportional scaling (the reason
    /// the runtime check only warned. The deviating (family, speed) set is
    /// pinned: a data edit that introduces a deviation outside it fails
    /// here. OCHRE's `ASHP Heater` 11.0 HSPF row ("Manual") joins the
    /// mini-split families in the deviation set: the reference's data is
    /// the reference's data (D-020).
    #[test]
    fn hspf_cop_monotone_in_shipped_csv() {
        let defaults_dir = shipped_defaults_dir();
        let rows = load_hvac_multispeed_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("HVAC Multispeed Parameters.csv"),
            None,
        )
        .expect("shipped multispeed CSV loads");
        let findings = check_hspf_cop_monotonicity(&rows);

        let mut by_family: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> =
            std::collections::BTreeMap::new();
        for (name, stage) in findings {
            by_family.entry(name).or_default().insert(stage);
        }
        let expected: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> = [
            ("ASHP Heater", [1, 2, 3, 4].into_iter().collect()),
            ("MSHP Heater", [1, 2, 3, 4].into_iter().collect()),
            ("MSHP Cooler", [1, 2, 3, 4].into_iter().collect()),
            ("Air Conditioner", [1].into_iter().collect()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        assert_eq!(
            by_family, expected,
            "shipped multispeed CSV COP deviations changed: edit the pin \
             only when the new curve is a measured part-load curve, not a \
             data-entry error"
        );
    }

    /// No shipped cooling row's top-speed COP may fall below half the
    /// SEER/EER-derived expectation (EnergyPlus StandardRatings.hh:71:
    /// COP = SEER / 3.412141633). A far-below value signals a data entry
    /// error; the runtime check moved here over the shipped CSV.
    #[test]
    fn top_speed_cop_not_far_below_seer_derivation() {
        const BTU_PER_HR_PER_W: f64 = 3.412141633;
        let defaults_dir = shipped_defaults_dir();
        let rows = load_hvac_multispeed_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("HVAC Multispeed Parameters.csv"),
            None,
        )
        .expect("shipped multispeed CSV loads");
        let mut violations = Vec::new();
        for row in &rows {
            let kind = row.efficiency_kind;
            if !matches!(kind, HvacRatingKind::Seer | HvacRatingKind::Eer) {
                continue;
            }
            let Some(&last_cop) = row.cops.last() else {
                continue;
            };
            let expected_cop = row.efficiency_value / BTU_PER_HR_PER_W;
            if last_cop < expected_cop * 0.5 {
                violations.push(format!(
                    "{} ({} {}: top-speed COP {last_cop:.3}, expected >= {:.3})",
                    row.hvac_name,
                    kind.as_str(),
                    row.efficiency_value,
                    expected_cop * 0.5
                ));
            }
        }
        assert!(
            violations.is_empty(),
            "shipped multispeed CSV has top-speed COPs far below the \
             SEER/EER derivation: {violations:?}"
        );
    }

    #[test]
    fn ashp_heater_4speed_cops_decline_with_speed() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        // Collect all ASHP Heater 4-speed HSPF rows sorted by efficiency.
        let mut ashp_heater_4sp: Vec<&HvacMultispeedParameters> = store
            .hvac_multispeed
            .iter()
            .filter(|r| {
                normalize_equipment_key(&r.hvac_name) == "ashp_heater"
                    && r.number_of_speeds == 4
                    && r.efficiency_kind == HvacRatingKind::Hspf
            })
            .collect();
        ashp_heater_4sp.sort_by(|a, b| {
            a.efficiency_value
                .partial_cmp(&b.efficiency_value)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        assert!(
            ashp_heater_4sp.len() >= 3,
            "expected at least 3 ASHP Heater 4-speed HSPF rows, got {}",
            ashp_heater_4sp.len()
        );

        // Within each row the per-stage COPs decline with speed: OCHRE's
        // rows carry this property (per-stage COPs drop as the stage rises).
        // The cross-tier proportionality a previous state of this test
        // pinned does not hold in the reference's data: its 11.0 HSPF row
        // ("Manual", COPs [4.55, 4.36, 4.17, 3.98]) sits below its 10.47
        // HSPF row, and the reference's data is the reference's data
        // (D-020).
        for row in &ashp_heater_4sp {
            for stage in 1..row.cops.len() {
                let cop_low = row.cops[stage - 1];
                let cop_curr = row.cops[stage];
                assert!(
                    cop_curr < cop_low,
                    "ASHP Heater {} HSPF COP at speed {} not below the previous speed: \
                     {cop_curr:.3} >= {cop_low:.3}",
                    row.efficiency_value,
                    stage + 1
                );
            }
        }
    }

    #[test]
    fn ashp_heater_11hspf_cop_lookup_returns_correct_values() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        let row = store
            .resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Heater",
                kind: HvacRatingKind::Hspf,
                value: 11.0,
                speeds: 4,
            })
            .expect("11.0 HSPF ASHP Heater 4-speed row should exist")
            .row;

        // OCHRE's row ("Manual"): COPs [4.55, 4.36, 4.17, 3.98]. A previous
        // state of the CSV scaled the 10.47 HSPF BEopt row by 11.0/10.47;
        // the reference's data is the reference's data (D-020).
        let expected_cops = [4.55, 4.36, 4.17, 3.98];
        for (i, (&actual, &expected)) in row.cops.iter().zip(expected_cops.iter()).enumerate() {
            assert!(
                (actual - expected).abs() < 0.02,
                "COP{} expected ~{expected}, got {actual}",
                i + 1
            );
        }
    }
}
