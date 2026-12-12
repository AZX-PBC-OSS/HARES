//! HVAC biquadratic curve sets: TOML and CSV loaders and sentinel sanitization.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use hares_physics::biquadratic::BiquadraticCurve;

use crate::schedule::PhysicalLineIndex;

use super::{
    DefaultsError, DefaultsInputLog, Swap, csv_error_reason, log_used, normalize_equipment_key,
    read_defaults_file, sorted_entries,
};

/// A named set of biquadratic curves for one HVAC speed variant.
///
/// Each variant (e.g. "Single_1", "Variable_2") contains curves for
/// capacity and EIR as functions of temperature, flow fraction, and
/// part-load ratio, plus operating bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct HvacCurveVariant {
    pub name: String,
    pub cap_t: BiquadraticCurve,
    pub cap_ff: [f64; 3],
    pub eir_t: BiquadraticCurve,
    pub eir_ff: [f64; 3],
    pub eir_plr: [f64; 3],
    pub ff_bounds: Option<(f64, f64)>,
    pub plf_bounds: Option<(f64, f64)>,
    /// Whether the source genuinely declared both temperature-bound axes.
    ///
    /// A missing temperature-bound row (CSV) or the OCHRE +/-100 Fahrenheit
    /// sentinel is not a declaration: the loader substitutes a fallback
    /// Celsius range and marks this `false` so a typed-curve emitter can
    /// leave the temperature bounds absent and let the equipment's physical
    /// operating envelope govern instead of pinning the synthetic fallback.
    pub temperature_bounds_declared: bool,
}

/// Collection of HVAC biquadratic curve variants for one equipment type.
#[derive(Debug, Clone, PartialEq)]
pub struct HvacCurveSet {
    pub variants: Vec<HvacCurveVariant>,
}

/// API alias for HVAC coefficient lookups.
pub type BiquadraticCoefficients = HvacCurveSet;

pub(super) fn load_hvac_curves_dir(
    base: &Path,
    log: &mut DefaultsInputLog,
    dir: &Path,
    swap: Swap<'_>,
) -> Result<HashMap<String, HvacCurveSet>, DefaultsError> {
    let mut map = HashMap::new();
    if !dir.exists() {
        return Ok(map);
    }
    for path in sorted_entries(dir)? {
        let ext = path.extension().map(|e| e.to_string_lossy().to_string());
        let stem = normalize_equipment_key(&path.file_stem().unwrap_or_default().to_string_lossy());

        match ext.as_deref() {
            Some("toml") => {
                let curve_set = load_hvac_curve_file(base, log, &path, swap)?;
                map.insert(stem, curve_set);
            }
            Some("csv") => {
                let curve_set = load_hvac_csv_file(base, log, &path, swap)?;
                map.insert(stem, curve_set);
            }
            _ => {}
        }
    }
    Ok(map)
}

/// Row names that must be present in every HVAC biquadratic CSV file for the
/// curve set to be physically valid. These are the biquadratic and quadratic
/// coefficient rows that define the equipment's capacity and EIR performance
/// curves. If any of these rows is absent — e.g. due to a typo like
/// `a_eirr_t` instead of `a_eir_t` — the loader returns
/// [`DefaultsError::MissingRow`] rather than silently substituting zeros,
/// because an all-zero coefficient set produces physically impossible results
/// (e.g. EIR = 0 → zero electricity consumption).
///
/// Non-critical rows (temperature bounds, flow-fraction bounds, PLF bounds)
/// have documented fallback values and are not in this list; their absence
/// emits a `tracing::warn!` but does not fail the load.
const CRITICAL_HVAC_ROWS: &[&str] = &[
    // EIR-temperature biquadratic coefficients [a, b, c, d, e, f]
    "a_eir_t",
    "b_eir_t",
    "c_eir_t",
    "d_eir_t",
    "e_eir_t",
    "f_eir_t",
    // EIR-flow-fraction quadratic coefficients [a, b, c]
    "a_eir_ff",
    "b_eir_ff",
    "c_eir_ff",
    // EIR-part-load-ratio quadratic coefficients [a, b, c]
    "a_eir_plr",
    "b_eir_plr",
    "c_eir_plr",
    // Capacity-temperature biquadratic coefficients [a, b, c, d, e, f]
    "a_cap_t",
    "b_cap_t",
    "c_cap_t",
    "d_cap_t",
    "e_cap_t",
    "f_cap_t",
    // Capacity-flow-fraction quadratic coefficients [a, b, c]
    "a_cap_ff",
    "b_cap_ff",
    "c_cap_ff",
];

/// Non-critical row names that have documented fallback values. Their absence
/// emits a `tracing::warn!` but does not fail the load.
const NON_CRITICAL_HVAC_ROWS: &[&str] = &[
    "min_Twb", "max_Twb", "min_Tdb", "max_Tdb", "min_ff", "max_ff", "min_plf", "max_plf",
];

/// OCHRE uses ±100 (°F) as a sentinel for "effectively unbounded" temperature
/// range in its HVAC heating CSV defaults
/// (`vendors/OCHRE/ochre/defaults/HVAC Heating/Biquadratic *.csv:23-26`).
/// The value is in Fahrenheit — OCHRE's internal unit — but HARES operates in
/// Celsius (SI) internally. A ±100 °C bound has no physical meaning for any
/// heat pump and would let biquadratic curves extrapolate far outside their
/// valid domain, producing implausible capacity/EIR predictions. We detect the
/// sentinel at the I/O boundary and replace it with physically meaningful
/// Celsius fallback bounds so no Fahrenheit value ever reaches the core.
const FAHRENHEIT_SENTINEL_MIN: f64 = -100.0;

const FAHRENHEIT_SENTINEL_MAX: f64 = 100.0;

/// Fallback Celsius temperature bounds used when a Fahrenheit sentinel is
/// detected or when temperature-bound rows are absent from a CSV. These match
/// the `get_row_with_default` defaults below and represent a wide but
/// physically meaningful operating range for residential HVAC equipment.
const FALLBACK_TWB_BOUNDS: (f64, f64) = (-10.0, 50.0);

const FALLBACK_TDB_BOUNDS: (f64, f64) = (-50.0, 60.0);

/// Check whether a `(min, max)` bound pair matches the OCHRE ±100 °F sentinel
/// convention for "unbounded" temperature range.
fn is_fahrenheit_sentinel(min: f64, max: f64) -> bool {
    min == FAHRENHEIT_SENTINEL_MIN && max == FAHRENHEIT_SENTINEL_MAX
}

/// Sanitise a single `(min, max)` temperature bound pair: if it matches the
/// OCHRE ±100 °F sentinel, replace it with the given Celsius fallback and
/// return `true` (sentinel detected). Otherwise return the original bounds
/// unchanged and `false`.
///
/// `bound_label` (e.g. `"Twb"`, `"Tdb"`) and `file_path` are used in the
/// warning so the operator can identify which file and which bound triggered
/// the replacement.
fn sanitise_sentinel_bounds(
    min: f64,
    max: f64,
    fallback: (f64, f64),
    bound_label: &str,
    file_path: &Path,
) -> (f64, f64, bool) {
    if is_fahrenheit_sentinel(min, max) {
        tracing::warn!(
            path = %file_path.display(),
            bound = %bound_label,
            raw_min = min,
            raw_max = max,
            fallback_min = fallback.0,
            fallback_max = fallback.1,
            "Fahrenheit sentinel (±100) detected in temperature bounds; \
             replacing with Celsius fallback",
        );
        #[cfg(feature = "observe")]
        tracing::info!(
            target: "observe",
            column = "hvac_sentinel_replaced",
            path = %file_path.display(),
            bound = %bound_label,
            count = 1u32,
            "Fahrenheit sentinel replaced with Celsius fallback",
        );
        (fallback.0, fallback.1, true)
    } else {
        (min, max, false)
    }
}

/// TOML structure for a single HVAC curve variant.
#[derive(Debug, Deserialize)]
struct RawHvacVariant {
    name: String,
    /// Biquadratic capacity-temperature coefficients [a, b, c, d, e, f].
    cap_t: [f64; 6],
    /// Quadratic capacity-flow-fraction coefficients [a, b, c].
    cap_ff: [f64; 3],
    /// Biquadratic EIR-temperature coefficients [a, b, c, d, e, f].
    eir_t: [f64; 6],
    /// Quadratic EIR-flow-fraction coefficients [a, b, c].
    eir_ff: [f64; 3],
    /// Quadratic EIR-part-load-ratio coefficients [a, b, c].
    eir_plr: [f64; 3],
    /// [min, max] wet-bulb temperature bounds (deg C).
    twb_bounds: [f64; 2],
    /// [min, max] dry-bulb temperature bounds (deg C).
    tdb_bounds: [f64; 2],
}

#[derive(Debug, Deserialize)]
struct RawHvacFile {
    variant: Vec<RawHvacVariant>,
}

fn load_hvac_curve_file(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<HvacCurveSet, DefaultsError> {
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let raw: RawHvacFile = toml::from_str(&content).map_err(|e| DefaultsError::MalformedToml {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let variants = raw
        .variant
        .into_iter()
        .map(|v| {
            let (twb_min, twb_max, twb_sentinel) = sanitise_sentinel_bounds(
                v.twb_bounds[0],
                v.twb_bounds[1],
                FALLBACK_TWB_BOUNDS,
                "Twb",
                path,
            );
            let (tdb_min, tdb_max, tdb_sentinel) = sanitise_sentinel_bounds(
                v.tdb_bounds[0],
                v.tdb_bounds[1],
                FALLBACK_TDB_BOUNDS,
                "Tdb",
                path,
            );
            HvacCurveVariant {
                name: v.name,
                cap_t: BiquadraticCurve {
                    coeffs: v.cap_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: v.cap_ff,
                eir_t: BiquadraticCurve {
                    coeffs: v.eir_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: v.eir_ff,
                eir_plr: v.eir_plr,
                ff_bounds: None,
                plf_bounds: None,
                temperature_bounds_declared: !twb_sentinel && !tdb_sentinel,
            }
        })
        .collect();
    Ok(HvacCurveSet { variants })
}

/// Parse OCHRE-format CSV biquadratic curves.
///
/// OCHRE CSV format: rows are coefficient names, columns are speed variants (transposed).
/// Row names: a_eir_t..f_eir_t, a_eir_ff..c_eir_ff, a_eir_plr..c_eir_plr,
///            a_cap_t..f_cap_t, a_cap_ff..c_cap_ff, min_Twb, max_Twb, min_Tdb, max_Tdb
fn load_hvac_csv_file(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<HvacCurveSet, DefaultsError> {
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::Reader::from_reader(content.as_bytes());

    let headers = rdr
        .headers()
        .map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?
        .clone();

    // First column is "Name", remaining are variant names.
    let variant_names: Vec<String> = headers.iter().skip(1).map(|s| s.to_string()).collect();
    let n_variants = variant_names.len();

    // Read all rows into a map: row_name → Vec<f64> (one per variant).
    // Each cell that is missing or fails to parse emits a `tracing::warn!`
    // with the row name, column index, and raw value, then falls back to 0.0.
    // The total count of zero-fallback events is recorded for observability.
    let mut data: HashMap<String, Vec<f64>> = HashMap::new();
    let mut zero_fallback_count = 0u32;
    for result in rdr.records() {
        let record = result.map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?;
        let row_name = record.get(0).unwrap_or("").to_string();
        let mut values = Vec::with_capacity(n_variants);
        for i in 1..=n_variants {
            match record.get(i) {
                None => {
                    tracing::warn!(
                        path = %path.display(),
                        row = %row_name,
                        column = i,
                        "missing column in HVAC CSV row; using 0.0 fallback",
                    );
                    zero_fallback_count += 1;
                    values.push(0.0);
                }
                Some(raw) => match raw.parse::<f64>() {
                    Ok(v) if v.is_finite() => values.push(v),
                    Ok(_) | Err(_) => {
                        tracing::warn!(
                            path = %path.display(),
                            row = %row_name,
                            column = i,
                            raw_value = raw,
                            "unparseable value in HVAC CSV row; using 0.0 fallback",
                        );
                        zero_fallback_count += 1;
                        values.push(0.0);
                    }
                },
            }
        }
        data.insert(row_name, values);
    }

    // Fail the entire file load if any critical coefficient row is absent.
    // A missing critical row (e.g. `a_eir_t` misspelled as `a_eirr_t`) would
    // silently produce all-zero coefficients, yielding physically impossible
    // results like EIR = 0 (zero electricity consumption).
    for &name in CRITICAL_HVAC_ROWS {
        if !data.contains_key(name) {
            return Err(DefaultsError::MissingRow {
                path: path.to_path_buf(),
                row_name: name.to_string(),
            });
        }
    }

    // Warn on missing non-critical rows that have documented fallback values.
    for &name in NON_CRITICAL_HVAC_ROWS {
        if !data.contains_key(name) {
            tracing::warn!(
                path = %path.display(),
                row = %name,
                "non-critical row missing in HVAC CSV; using fallback values",
            );
        }
    }

    // Observer capture: record the total zero-fallback count for this file
    // so monitoring can alert on data-quality regressions in shipped CSVs.
    #[cfg(feature = "observe")]
    if zero_fallback_count > 0 {
        tracing::info!(
            target: "observe",
            column = "hvac_csv_zero_fallback",
            path = %path.display(),
            count = zero_fallback_count,
            "zero-fallback events during HVAC CSV load",
        );
    }
    // Why: zero_fallback_count is only read by the observe feature path;
    // without that feature the count is accumulated but never consumed.
    // The count tracking is always compiled to keep the parsing logic
    // cfg-free, so we explicitly discard the value when observe is off.
    #[cfg(not(feature = "observe"))]
    let _ = zero_fallback_count;

    let get_row = |name: &str| -> Vec<f64> {
        data.get(name)
            .cloned()
            .unwrap_or_else(|| vec![0.0; n_variants])
    };
    let get_row_with_default = |name: &str, default: f64| -> Vec<f64> {
        data.get(name)
            .cloned()
            .unwrap_or_else(|| vec![default; n_variants])
    };
    let ff_min_row = data.get("min_ff").cloned();
    let ff_max_row = data.get("max_ff").cloned();
    let plf_min_row = data.get("min_plf").cloned();
    let plf_max_row = data.get("max_plf").cloned();
    // A temperature-bound axis is only genuinely declared when both of its
    // rows are present: an absent row falls back to the synthetic Celsius
    // range, which is not a declaration.
    let twb_rows_present = data.contains_key("min_Twb") && data.contains_key("max_Twb");
    let tdb_rows_present = data.contains_key("min_Tdb") && data.contains_key("max_Tdb");

    let variants: Vec<HvacCurveVariant> = (0..n_variants)
        .map(|i| {
            let eir_t = [
                get_row("a_eir_t")[i],
                get_row("b_eir_t")[i],
                get_row("c_eir_t")[i],
                get_row("d_eir_t")[i],
                get_row("e_eir_t")[i],
                get_row("f_eir_t")[i],
            ];
            let cap_t = [
                get_row("a_cap_t")[i],
                get_row("b_cap_t")[i],
                get_row("c_cap_t")[i],
                get_row("d_cap_t")[i],
                get_row("e_cap_t")[i],
                get_row("f_cap_t")[i],
            ];
            let twb_min = get_row_with_default("min_Twb", FALLBACK_TWB_BOUNDS.0)[i];
            let twb_max = get_row_with_default("max_Twb", FALLBACK_TWB_BOUNDS.1)[i];
            let tdb_min = get_row_with_default("min_Tdb", FALLBACK_TDB_BOUNDS.0)[i];
            let tdb_max = get_row_with_default("max_Tdb", FALLBACK_TDB_BOUNDS.1)[i];

            // Sanitise OCHRE ±100 °F sentinel values at the I/O boundary so
            // no Fahrenheit value reaches the internal (Celsius) model.
            let (twb_min, twb_max, twb_sentinel) =
                sanitise_sentinel_bounds(twb_min, twb_max, FALLBACK_TWB_BOUNDS, "Twb", path);
            let (tdb_min, tdb_max, tdb_sentinel) =
                sanitise_sentinel_bounds(tdb_min, tdb_max, FALLBACK_TDB_BOUNDS, "Tdb", path);

            HvacCurveVariant {
                name: variant_names[i].clone(),
                cap_t: BiquadraticCurve {
                    coeffs: cap_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: [
                    get_row("a_cap_ff")[i],
                    get_row("b_cap_ff")[i],
                    get_row("c_cap_ff")[i],
                ],
                eir_t: BiquadraticCurve {
                    coeffs: eir_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: [
                    get_row("a_eir_ff")[i],
                    get_row("b_eir_ff")[i],
                    get_row("c_eir_ff")[i],
                ],
                eir_plr: [
                    get_row("a_eir_plr")[i],
                    get_row("b_eir_plr")[i],
                    get_row("c_eir_plr")[i],
                ],
                ff_bounds: match (&ff_min_row, &ff_max_row) {
                    (Some(mins), Some(maxs)) => Some((mins[i], maxs[i])),
                    _ => None,
                },
                plf_bounds: match (&plf_min_row, &plf_max_row) {
                    (Some(mins), Some(maxs)) => Some((mins[i], maxs[i])),
                    _ => None,
                },
                temperature_bounds_declared: twb_rows_present
                    && tdb_rows_present
                    && !twb_sentinel
                    && !tdb_sentinel,
            }
        })
        .collect();

    Ok(HvacCurveSet { variants })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::DefaultsStore;
    use crate::defaults::test_support::*;
    use std::io::Write;

    #[test]
    fn loads_hvac_curve_set_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        let hvac_dir = dir.path().join("hvac_cooling");
        std::fs::create_dir_all(&hvac_dir).unwrap();
        let mut f = std::fs::File::create(hvac_dir.join("air_conditioner.toml")).unwrap();
        write!(
            f,
            r#"
[[variant]]
name = "Single_1"
cap_t = [1.5509, -0.07505, 0.0031, 0.0024, -0.00005, -0.00043]
cap_ff = [0.718605468, 0.41009989, -0.128705457]
eir_t = [-0.30428, 0.11805, -0.00342, -0.00626, 0.0007, -0.00047]
eir_ff = [1.32299905, -0.477711207, 0.154712157]
eir_plr = [0.93, 0.07, 0.0]
twb_bounds = [13.88, 23.88]
tdb_bounds = [18.33, 51.66]
"#
        )
        .unwrap();

        create_subdirs(
            dir.path(),
            &[
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let curves = store
            .hvac_cooling_coefficients("Air Conditioner")
            .expect("air_conditioner curves");
        assert_eq!(curves.variants.len(), 1);
        assert_eq!(curves.variants[0].name, "Single_1");

        let cap = &curves.variants[0].cap_t;
        assert!((cap.coeffs[0] - 1.5509).abs() < 1e-10);
        assert!((cap.x1_bounds.0 - 13.88).abs() < 1e-10);
    }

    #[test]
    fn hvac_csv_missing_temperature_bounds_uses_tightened_fallbacks_and_reads_plf_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("mshp.csv");
        std::fs::write(
            &csv_path,
            "Name,Variable_1\n\
a_eir_t,0.1\n\
b_eir_t,0.0\n\
c_eir_t,0.0\n\
d_eir_t,0.0\n\
e_eir_t,0.0\n\
f_eir_t,0.0\n\
a_eir_ff,1.0\n\
b_eir_ff,0.0\n\
c_eir_ff,0.0\n\
a_eir_plr,1.0\n\
b_eir_plr,0.0\n\
c_eir_plr,0.0\n\
a_cap_t,1.0\n\
b_cap_t,0.0\n\
c_cap_t,0.0\n\
d_cap_t,0.0\n\
e_cap_t,0.0\n\
f_cap_t,0.0\n\
a_cap_ff,1.0\n\
b_cap_ff,0.0\n\
c_cap_ff,0.0\n\
min_plf,0.48\n\
max_plf,1.0\n",
        )
        .unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];
        assert_eq!(v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert_eq!(v.plf_bounds, Some((0.48, 1.0)));
        assert_eq!(v.ff_bounds, None);
        assert!(
            !v.temperature_bounds_declared,
            "absent temperature-bound rows are not a declaration"
        );
    }

    #[test]
    fn heating_bounds_sentinel_detected_and_replaced_with_celsius_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("ashp_heater.csv");
        write_minimal_hvac_csv(&csv_path, (-100.0, 100.0), (-100.0, 100.0));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS,
            "sentinel Twb bounds should be replaced with Celsius fallback"
        );
        assert_eq!(
            v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS,
            "sentinel Tdb bounds should be replaced with Celsius fallback"
        );
        assert_eq!(v.eir_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.eir_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert!(
            !v.temperature_bounds_declared,
            "a Fahrenheit sentinel is not a genuine declaration"
        );
    }

    #[test]
    fn cooling_bounds_not_flagged_as_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("ashp_cooler.csv");
        write_minimal_hvac_csv(&csv_path, (13.88, 23.88), (18.33, 51.66));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds,
            (13.88, 23.88),
            "physically correct Celsius Twb bounds must be preserved"
        );
        assert_eq!(
            v.cap_t.x2_bounds,
            (18.33, 51.66),
            "physically correct Celsius Tdb bounds must be preserved"
        );
        assert_eq!(v.eir_t.x1_bounds, (13.88, 23.88));
        assert_eq!(v.eir_t.x2_bounds, (18.33, 51.66));
        assert!(
            v.temperature_bounds_declared,
            "genuine Celsius temperature bounds are a declaration"
        );
    }

    #[test]
    fn non_sentinel_negative_bounds_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("cold_climate_heater.csv");
        write_minimal_hvac_csv(&csv_path, (-20.0, 30.0), (-20.0, 50.0));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds,
            (-20.0, 30.0),
            "genuinely intended negative Celsius bounds must not be replaced"
        );
        assert_eq!(
            v.cap_t.x2_bounds,
            (-20.0, 50.0),
            "genuinely intended negative Celsius bounds must not be replaced"
        );
        assert_eq!(v.eir_t.x1_bounds, (-20.0, 30.0));
        assert_eq!(v.eir_t.x2_bounds, (-20.0, 50.0));
        assert!(
            v.temperature_bounds_declared,
            "genuine negative Celsius bounds are a declaration"
        );
    }

    // Silent zero-fallback regression tests.

    #[test]
    fn missing_critical_row_fails_load() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("bad.csv");
        write_complete_hvac_csv(&csv_path);

        // Remove the `a_eir_t` line to simulate a typo (e.g. `a_eirr_t`).
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| !line.starts_with("a_eir_t,"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let result = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None);
        assert!(
            matches!(
                &result,
                Err(DefaultsError::MissingRow { row_name, .. }) if row_name == "a_eir_t"
            ),
            "missing a_eir_t row must return MissingRow error, got: {result:?}",
        );
    }

    #[test]
    fn critical_row_missing_propagates_through_load_hvac_curves_dir() {
        let dir = tempfile::tempdir().unwrap();
        let hvac_dir = dir.path().join("hvac_cooling");
        std::fs::create_dir(&hvac_dir).unwrap();
        let csv_path = hvac_dir.join("bad.csv");
        write_complete_hvac_csv(&csv_path);

        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| !line.starts_with("a_eir_t,"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let result = load_hvac_curves_dir(&hvac_dir, &mut DefaultsInputLog::new(), &hvac_dir, None);
        assert!(
            matches!(
                &result,
                Err(DefaultsError::MissingRow { row_name, .. }) if row_name == "a_eir_t"
            ),
            "missing a_eir_t row must propagate as MissingRow error through load_hvac_curves_dir, got: {result:?}",
        );
    }

    /// A structurally malformed HVAC curve row names its physical 1-based
    /// line on CRLF input, counting the blank lines the reader skipped.
    #[test]
    fn hvac_curve_csv_malformed_crlf_row_reports_its_physical_line() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("malformed.csv");
        std::fs::write(
            &csv_path,
            concat!(
                "Name,Single_1\r\n",
                "\r\n",
                "\r\n",
                "a_eir_t,1.0\r\n",
                "short\r\n",
            ),
        )
        .unwrap();

        let err = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect_err("a structurally malformed row must fail the load");
        let reason = match err {
            DefaultsError::MalformedToml { reason, .. } => reason,
            other => panic!("expected MalformedToml, got: {other:?}"),
        };
        assert!(
            reason.contains("row 5"),
            "the malformed row is physical line 5, got: {reason}"
        );
        assert!(
            reason.contains("expected 2 columns, found 1"),
            "the structured cause must be preserved, got: {reason}"
        );
    }

    #[test]
    fn missing_noncritical_row_loads_with_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("no_bounds.csv");
        write_complete_hvac_csv(&csv_path);

        // Strip the four temperature-bound rows (non-critical).
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| {
                !line.starts_with("min_Twb,")
                    && !line.starts_with("max_Twb,")
                    && !line.starts_with("min_Tdb,")
                    && !line.starts_with("max_Tdb,")
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("non-critical rows missing must still load");
        let v = &set.variants[0];

        // Fallback bounds must be applied when temperature rows are absent.
        assert_eq!(v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert_eq!(v.eir_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.eir_t.x2_bounds, FALLBACK_TDB_BOUNDS);
    }

    #[test]
    fn unparseable_value_produces_zero_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("bad_value.csv");
        write_complete_hvac_csv(&csv_path);

        // Replace the `a_eir_t` value with an unparseable string.
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content.replace("a_eir_t,-0.30428", "a_eir_t,abc");
        std::fs::write(&csv_path, modified).unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("unparseable value must not fail the load");
        let v = &set.variants[0];

        // The unparseable cell must fall back to 0.0 while the rest of the
        // row's coefficients are parsed correctly.
        assert!(
            (v.eir_t.coeffs[0] - 0.0).abs() < f64::EPSILON,
            "unparseable a_eir_t must be 0.0, got {}",
            v.eir_t.coeffs[0],
        );
        assert!(
            (v.eir_t.coeffs[1] - 0.11805).abs() < 1e-10,
            "b_eir_t must still be parsed correctly, got {}",
            v.eir_t.coeffs[1],
        );
    }

    #[test]
    fn well_formed_csv_produces_correct_coefficients() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("good.csv");
        write_complete_hvac_csv(&csv_path);

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("well-formed CSV must load");
        let v = &set.variants[0];

        // Every coefficient must match the CSV exactly — if any zero-fallback
        // had occurred, the coefficient would be 0.0 instead.
        assert!((v.eir_t.coeffs[0] - (-0.30428)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[1] - 0.11805).abs() < 1e-10);
        assert!((v.eir_t.coeffs[2] - (-0.00342)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[3] - (-0.00626)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[4] - 0.0007).abs() < 1e-10);
        assert!((v.eir_t.coeffs[5] - (-0.00047)).abs() < 1e-10);

        assert!((v.cap_t.coeffs[0] - 1.5509).abs() < 1e-10);
        assert!((v.cap_t.coeffs[1] - (-0.07505)).abs() < 1e-10);
        assert!((v.cap_t.coeffs[2] - 0.0031).abs() < 1e-10);

        assert!((v.cap_ff[0] - 0.718605468).abs() < 1e-10);
        assert!((v.eir_ff[0] - 1.32299905).abs() < 1e-10);
        assert!((v.eir_plr[0] - 0.93).abs() < 1e-10);

        // Temperature bounds must be preserved exactly.
        assert_eq!(v.cap_t.x1_bounds, (13.88, 23.88));
        assert_eq!(v.cap_t.x2_bounds, (18.33, 51.66));
    }

    #[test]
    fn all_shipped_hvac_csvs_load_successfully() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");

        let csv_dirs = [
            defaults_dir.join("hvac_cooling"),
            defaults_dir.join("hvac_heating"),
        ];

        for dir in &csv_dirs {
            let entries = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
            for entry in entries {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|ext| ext != "csv") {
                    continue;
                }

                let set = load_hvac_csv_file(&path, &mut DefaultsInputLog::new(), &path, None)
                    .unwrap_or_else(|e| {
                        panic!(
                            "shipped HVAC CSV {} must load successfully: {e}",
                            path.display()
                        )
                    });

                // Each variant must have non-zero leading coefficients for
                // both the EIR and capacity biquadratic curves. A zero value
                // here would indicate a parse failure or missing row that
                // silently fell back to 0.0.
                for v in &set.variants {
                    assert!(
                        v.eir_t.coeffs[0] != 0.0,
                        "{}: variant {} has a_eir_t = 0 (zero-fallback suspected)",
                        path.display(),
                        v.name,
                    );
                    assert!(
                        v.cap_t.coeffs[0] != 0.0,
                        "{}: variant {} has a_cap_t = 0 (zero-fallback suspected)",
                        path.display(),
                        v.name,
                    );
                }
            }
        }
    }
}
