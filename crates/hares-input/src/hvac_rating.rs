//! Unified HVAC rating vocabulary and continuous multi-speed resolution types.
//!
//! One typed vocabulary is shared by the HPXML reader (`hvac_values`), the
//! defaults store (`defaults`), and the resolver (`resolve_hvac`): an
//! [`HvacRatingKind`] names an efficiency metric, a [`HvacRating`] pairs that
//! kind with a value, and [`canonicalize_rating`] folds the `*2` transition
//! metrics onto their legacy base with the provenance-bearing
//! [`RatingConversion`] that produced the result.
//!
//! [`DefaultsStore::resolve_hvac_multispeed`](crate::defaults::DefaultsStore::resolve_hvac_multispeed)
//! resolves a [`MultispeedQuery`] against the shipped
//! `HVAC Multispeed Parameters.csv` family tables and reports the result as a
//! [`ResolvedMultispeed`]: the stage row plus the orthogonal [`RatingMatch`]
//! (how the efficiency was obtained) and [`SpeedMatch`] (how the stage count
//! was obtained).

use std::borrow::Cow;

use hares_physics::hvac_ratings::{
    iso16358_fsd_cspf_to_eer_35, park_2020_ductless_vsd_cspf_to_seer_ip,
};
use serde::{Deserialize, Serialize};

/// Tolerance within which a requested rating counts as an exact anchor hit.
///
/// An exact hit returns the stored row by reference with no interpolation
/// arithmetic and no per-stage buffer allocation.
pub const HVAC_MULTISPEED_EXACT_TOL: f64 = 1e-12;

/// Lower clamp for a vapor-compression or heat-pump COP produced by
/// proportional extrapolation.
pub const DX_EXTRAPOLATED_COP_MIN: f64 = 0.5;
/// Upper clamp for a vapor-compression or heat-pump COP produced by
/// proportional extrapolation.
pub const DX_EXTRAPOLATED_COP_MAX: f64 = 20.0;
/// Lower clamp for a combustion efficiency (`AFUE`/`Percent`) produced by
/// proportional extrapolation.
pub const COMBUSTION_EXTRAPOLATED_EFF_MIN: f64 = 0.5;
/// Upper clamp for a combustion efficiency (`AFUE`/`Percent`) produced by
/// proportional extrapolation.
pub const COMBUSTION_EXTRAPOLATED_EFF_MAX: f64 = 1.0;

/// `SEER2` to `SEER` factor for ducted split and packaged systems
/// (RESNET MINHERS Addendum 71f: ratio 0.95).
pub const SEER2_TO_SEER_FACTOR: f64 = 1.0 / 0.95;
/// `HSPF2` to `HSPF` factor for ducted split systems (RESNET MINHERS
/// Addendum 71f: ratio 0.85).
pub const HSPF2_TO_HSPF_FACTOR: f64 = 1.0 / 0.85;
/// `HSPF2` to `HSPF` factor for ductless systems (RESNET MINHERS Addendum
/// 71f: ratio 0.90).
pub const HSPF2_TO_HSPF_FACTOR_DUCTLESS: f64 = 1.0 / 0.90;
/// `EER2` to `EER` factor for ducted split and packaged systems
/// (ANSI/RESNET/ICC 301-2022 Addendum C-2024 Table 4.4.4.1(1): ratio 0.95).
pub const EER2_TO_EER_FACTOR_DUCTED: f64 = 1.0 / 0.95;
/// `EER2` to `EER` factor for ductless systems (ANSI/RESNET/ICC 301-2022
/// Addendum C-2024 Table 4.4.4.1(1): ratio 1.00).
pub const EER2_TO_EER_FACTOR_DUCTLESS: f64 = 1.0;
/// `CEER` to `EER` factor for room air conditioners (CEC conversion table).
pub const CEER_TO_EER_FACTOR: f64 = 1.01;

/// One HPXML/HVAC efficiency metric: the typed form of the `<Units>` token
/// and of the `HVAC Efficiency` kind column in the multispeed CSV.
///
/// The variants are explicit so a new seasonal metric extends the enum with
/// compiler-enforced exhaustiveness rather than a stringly-typed fallback.
///
/// The serde spelling is `SCREAMING_SNAKE_CASE`, so the wire form is the
/// canonical uppercase metric name (`"SEER2"`, `"KW_PER_TON"`, `"CSPF"`)
/// rather than the display label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HvacRatingKind {
    Seer,
    Seer2,
    Eer,
    Eer2,
    Ceer,
    KwPerTon,
    Hspf,
    Hspf2,
    Afue,
    Percent,
    Cop,
    Cspf,
}

impl HvacRatingKind {
    /// Every metric, in canonical order.
    pub const ALL: [HvacRatingKind; 12] = [
        HvacRatingKind::Seer,
        HvacRatingKind::Seer2,
        HvacRatingKind::Eer,
        HvacRatingKind::Eer2,
        HvacRatingKind::Ceer,
        HvacRatingKind::KwPerTon,
        HvacRatingKind::Hspf,
        HvacRatingKind::Hspf2,
        HvacRatingKind::Afue,
        HvacRatingKind::Percent,
        HvacRatingKind::Cop,
        HvacRatingKind::Cspf,
    ];

    /// The canonical HPXML `<Units>` spelling.
    #[must_use]
    pub fn unit_label(self) -> &'static str {
        match self {
            HvacRatingKind::Seer => "SEER",
            HvacRatingKind::Seer2 => "SEER2",
            HvacRatingKind::Eer => "EER",
            HvacRatingKind::Eer2 => "EER2",
            HvacRatingKind::Ceer => "CEER",
            HvacRatingKind::KwPerTon => "kW/ton",
            HvacRatingKind::Hspf => "HSPF",
            HvacRatingKind::Hspf2 => "HSPF2",
            HvacRatingKind::Afue => "AFUE",
            HvacRatingKind::Percent => "Percent",
            HvacRatingKind::Cop => "COP",
            HvacRatingKind::Cspf => "CSPF",
        }
    }

    /// The uppercase spelling used in warnings and the multispeed CSV kind
    /// column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HvacRatingKind::Seer => "SEER",
            HvacRatingKind::Seer2 => "SEER2",
            HvacRatingKind::Eer => "EER",
            HvacRatingKind::Eer2 => "EER2",
            HvacRatingKind::Ceer => "CEER",
            HvacRatingKind::KwPerTon => "KW/TON",
            HvacRatingKind::Hspf => "HSPF",
            HvacRatingKind::Hspf2 => "HSPF2",
            HvacRatingKind::Afue => "AFUE",
            HvacRatingKind::Percent => "PERCENT",
            HvacRatingKind::Cop => "COP",
            HvacRatingKind::Cspf => "CSPF",
        }
    }

    /// The domain validation error field this metric reports under.
    #[must_use]
    pub fn error_field(self) -> &'static str {
        match self {
            HvacRatingKind::Seer => "SEER",
            HvacRatingKind::Seer2 => "SEER2",
            HvacRatingKind::Eer => "EER",
            HvacRatingKind::Eer2 => "EER2",
            HvacRatingKind::Ceer => "CEER",
            HvacRatingKind::KwPerTon => "CoolingEfficiency",
            HvacRatingKind::Hspf => "HSPF",
            HvacRatingKind::Hspf2 => "HSPF2",
            HvacRatingKind::Afue => "AFUE",
            HvacRatingKind::Percent => "HeatingEfficiency",
            HvacRatingKind::Cop => "COP",
            HvacRatingKind::Cspf => "CSPF",
        }
    }

    /// Parse a metric from its `<Units>` token or CSV kind, case-insensitively.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_uppercase().as_str() {
            "SEER" => Some(HvacRatingKind::Seer),
            "SEER2" => Some(HvacRatingKind::Seer2),
            "EER" => Some(HvacRatingKind::Eer),
            "EER2" => Some(HvacRatingKind::Eer2),
            "CEER" => Some(HvacRatingKind::Ceer),
            "KW/TON" => Some(HvacRatingKind::KwPerTon),
            "HSPF" => Some(HvacRatingKind::Hspf),
            "HSPF2" => Some(HvacRatingKind::Hspf2),
            "AFUE" => Some(HvacRatingKind::Afue),
            "PERCENT" => Some(HvacRatingKind::Percent),
            "COP" => Some(HvacRatingKind::Cop),
            "CSPF" => Some(HvacRatingKind::Cspf),
            _ => None,
        }
    }

    /// The lower and upper clamp applied to a proportional extrapolation of
    /// this metric.
    #[must_use]
    pub fn extrapolation_bounds(self) -> (f64, f64) {
        match self {
            HvacRatingKind::Afue | HvacRatingKind::Percent => (
                COMBUSTION_EXTRAPOLATED_EFF_MIN,
                COMBUSTION_EXTRAPOLATED_EFF_MAX,
            ),
            HvacRatingKind::Seer
            | HvacRatingKind::Seer2
            | HvacRatingKind::Eer
            | HvacRatingKind::Eer2
            | HvacRatingKind::Ceer
            | HvacRatingKind::KwPerTon
            | HvacRatingKind::Hspf
            | HvacRatingKind::Hspf2
            | HvacRatingKind::Cop
            | HvacRatingKind::Cspf => (DX_EXTRAPOLATED_COP_MIN, DX_EXTRAPOLATED_COP_MAX),
        }
    }
}

/// A metric paired with its value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacRating {
    pub kind: HvacRatingKind,
    pub value: f64,
}

impl HvacRating {
    #[must_use]
    pub fn new(kind: HvacRatingKind, value: f64) -> Self {
        Self { kind, value }
    }
}

/// How a [`CanonicalRating`] was obtained from the stated rating.
///
/// The variants name the conversion the value passed through so a caller can
/// distinguish a directly stated rating from a regression, linear, or
/// primary-source conversion. The CSPF conversions are constructed by the
/// native CSPF canonicalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatingConversion {
    /// The stated metric is already the canonical metric.
    Direct,
    /// A `*2` transition metric folded onto its legacy base by the applicable
    /// RESNET table (`SEER2`/`HSPF2`: Addendum 71f; `EER2`: 301-2022 Addendum
    /// C-2024).
    ResnetRegression,
    /// A `CEER` folded onto `EER` by the CEC linear factor.
    CeerLinear,
    /// A `kW/ton` inverted exactly to `EER` (`12 / kW/ton`).
    KwPerTonExact,
    /// An ISO 16358-1:2013 fixed-speed `CSPF` conversion.
    Iso16358FixedSpeed,
    /// The Park et al. (2020) ductless variable-speed `CSPF` bridge.
    Park2020DuctlessVsd,
}

/// A rating folded onto the canonical base metric with its conversion
/// provenance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanonicalRating {
    /// The canonical base metric (for example `Eer` for a stated `Eer2`).
    pub kind: HvacRatingKind,
    /// The value expressed in the canonical base metric.
    pub value: f64,
    /// How the canonical value was obtained.
    pub conversion: RatingConversion,
}

/// The `Percent` value normalized to a fraction.
///
/// HPXML `Percent` values are conventionally fractions in `(0, 1]`, but some
/// sources supply percent-out-of-100 form. A value above `1.0` is divided by
/// `100`; a value at or below `1.0` is already a fraction (`1.0` is
/// unambiguous: 100 percent).
#[must_use]
pub fn percent_to_fraction(value: f64) -> f64 {
    if value > 1.0 { value / 100.0 } else { value }
}

/// The `EER2` to `EER` factor for the equipment's ducting.
#[must_use]
pub fn eer2_to_eer_factor(is_ductless: bool) -> f64 {
    if is_ductless {
        EER2_TO_EER_FACTOR_DUCTLESS
    } else {
        EER2_TO_EER_FACTOR_DUCTED
    }
}

/// The `SEER2` to `SEER` factor for the equipment's ducting.
#[must_use]
pub fn seer2_to_seer_factor(is_ductless: bool) -> f64 {
    if is_ductless {
        1.0
    } else {
        SEER2_TO_SEER_FACTOR
    }
}

/// The `HSPF2` to `HSPF` factor for the equipment's ducting.
#[must_use]
pub fn hspf2_to_hspf_factor(is_ductless: bool) -> f64 {
    if is_ductless {
        HSPF2_TO_HSPF_FACTOR_DUCTLESS
    } else {
        HSPF2_TO_HSPF_FACTOR
    }
}

/// Fold a stated rating onto the canonical base metric with its provenance.
///
/// The `*2` transition metrics fold onto their legacy base by the applicable
/// RESNET table (Addendum 71f for `SEER2`/`HSPF2`, 301-2022 Addendum C-2024 for
/// `EER2`), `CEER` folds onto `EER` by the CEC linear factor, and
/// `kW/ton` inverts exactly to `EER`. `Percent` is normalized to a fraction,
/// and `CSPF` uses the fixed-speed ISO 16358-1 conversion. Every other metric
/// passes through as [`RatingConversion::Direct`].
#[must_use]
pub fn canonicalize_rating(kind: HvacRatingKind, value: f64, is_ductless: bool) -> CanonicalRating {
    use HvacRatingKind::*;
    match kind {
        Seer => CanonicalRating {
            kind: Seer,
            value,
            conversion: RatingConversion::Direct,
        },
        Seer2 => CanonicalRating {
            kind: Seer,
            value: value * seer2_to_seer_factor(is_ductless),
            conversion: RatingConversion::ResnetRegression,
        },
        Eer => CanonicalRating {
            kind: Eer,
            value,
            conversion: RatingConversion::Direct,
        },
        Eer2 => CanonicalRating {
            kind: Eer,
            value: value * eer2_to_eer_factor(is_ductless),
            conversion: RatingConversion::ResnetRegression,
        },
        Ceer => CanonicalRating {
            kind: Eer,
            value: value * CEER_TO_EER_FACTOR,
            conversion: RatingConversion::CeerLinear,
        },
        KwPerTon => CanonicalRating {
            kind: Eer,
            value: 12.0 / value,
            conversion: RatingConversion::KwPerTonExact,
        },
        Hspf => CanonicalRating {
            kind: Hspf,
            value,
            conversion: RatingConversion::Direct,
        },
        Hspf2 => CanonicalRating {
            kind: Hspf,
            value: value * hspf2_to_hspf_factor(is_ductless),
            conversion: RatingConversion::ResnetRegression,
        },
        Afue => CanonicalRating {
            kind: Afue,
            value,
            conversion: RatingConversion::Direct,
        },
        Percent => CanonicalRating {
            kind: Percent,
            value: percent_to_fraction(value),
            conversion: RatingConversion::Direct,
        },
        Cop => CanonicalRating {
            kind: Cop,
            value,
            conversion: RatingConversion::Direct,
        },
        Cspf => CanonicalRating {
            kind: Eer,
            value: iso16358_fsd_cspf_to_eer_35(value),
            conversion: RatingConversion::Iso16358FixedSpeed,
        },
    }
}

/// Canonicalize a ductless variable-speed `CSPF` rating through the Park et
/// al. (2020) Table B1 alternative linear fit, producing the bridged U.S.
/// `SEER` in Btu/Wh.
///
/// This is the scoped multi-speed bridge: the fixed-speed
/// [`canonicalize_rating`] `CSPF` arm converts to a rated 35 C `EER`, whereas
/// a variable-speed ductless mini-split maps to a `SEER` for the `SEER` stage
/// family.
#[must_use]
pub fn canonicalize_cspf_ductless_vsd(cspf: f64) -> CanonicalRating {
    CanonicalRating {
        kind: HvacRatingKind::Seer,
        value: park_2020_ductless_vsd_cspf_to_seer_ip(cspf),
        conversion: RatingConversion::Park2020DuctlessVsd,
    }
}

/// One row from `defaults/HVAC Multispeed Parameters.csv`.
#[derive(Debug, Clone, PartialEq)]
pub struct HvacMultispeedParameters {
    pub hvac_name: String,
    pub efficiency_kind: HvacRatingKind,
    pub efficiency_value: f64,
    pub number_of_speeds: usize,
    pub capacity_ratios: Vec<f64>,
    pub airflow_ratios: Vec<f64>,
    pub cops: Vec<f64>,
    pub shrs: Vec<f64>,
}

/// A request for one multi-speed stage table from the defaults store.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MultispeedQuery<'a> {
    /// The equipment family name as it appears in the CSV `HVAC Name` column.
    pub equipment_name: &'a str,
    /// The efficiency metric the rating is stated in.
    pub kind: HvacRatingKind,
    /// The stated rating value.
    pub value: f64,
    /// The number of stages the equipment needs.
    pub speeds: usize,
}

/// How the requested rating related to the stored efficiency anchors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RatingMatch {
    /// The requested rating matched a stored anchor within
    /// [`HVAC_MULTISPEED_EXACT_TOL`].
    Exact,
    /// The requested rating lay strictly between two anchors; the stage
    /// tables were linearly interpolated.
    Interpolated {
        lower: HvacRating,
        upper: HvacRating,
        fraction: f64,
    },
    /// The requested rating lay outside the family's anchor range; the
    /// boundary anchor was scaled proportionally.
    Extrapolated {
        anchor: HvacRating,
        /// Whether one or more extrapolated COPs hit the physical clamp.
        clamped: bool,
    },
}

/// How the requested stage count related to the stored family's stage count.
#[derive(Debug, Clone, PartialEq)]
pub enum SpeedMatch {
    /// The stored family carries exactly the requested stage count.
    Declared,
    /// The stored family carries more stages; the endpoints-preserving subset
    /// was selected.
    Downsampled {
        /// The stored family's stage count.
        source_speeds: usize,
        /// The source stage indices selected, in ascending order.
        indices: Vec<usize>,
        /// The source row's top-stage capacity ratio (preserved verbatim).
        source_top_capacity_ratio: f64,
    },
}

/// The full provenance of one multi-speed resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct MultispeedMatch {
    /// How the efficiency was obtained.
    pub rating: RatingMatch,
    /// How the stage count was obtained.
    pub speed: SpeedMatch,
    /// Whether the two interpolation brackets' airflow ratios disagreed and
    /// the lower bracket's ratios were used.
    pub airflow_mismatch: bool,
    /// The curve set the equipment should fall back to when the stored family
    /// has no matching per-stage curves, named for the operator.
    pub curve_fallback: Option<String>,
}

/// One resolved multi-speed stage table with its provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMultispeed<'a> {
    /// The stage table. Borrowed verbatim on an exact declared hit; owned
    /// when the stage table was interpolated, extrapolated, or downsampled.
    pub row: Cow<'a, HvacMultispeedParameters>,
    /// How the row was obtained.
    pub match_kind: MultispeedMatch,
}

/// Why a multi-speed resolution request could not be satisfied.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MultispeedResolveError {
    /// The requested rating was not finite or was not positive.
    InvalidRating,
    /// The requested stage count was zero.
    UnsupportedSpeedCount,
    /// The store carries no family for the requested equipment and metric
    /// that can supply the requested stage count. `available_kinds` and
    /// `available_speeds` name what the store does carry for the equipment.
    NoFamily {
        available_kinds: Vec<HvacRatingKind>,
        available_speeds: Vec<usize>,
    },
    /// Two interpolation brackets disagreed on their capacity ratios or SHR
    /// count, so the interpolation is not physically meaningful.
    IncompatibleBracketShape,
}

impl std::fmt::Display for MultispeedResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MultispeedResolveError::InvalidRating => {
                write!(f, "multi-speed rating must be finite and positive")
            }
            MultispeedResolveError::UnsupportedSpeedCount => {
                write!(f, "multi-speed lookup needs at least one speed")
            }
            MultispeedResolveError::NoFamily {
                available_kinds,
                available_speeds,
            } => {
                let kinds = if available_kinds.is_empty() {
                    "none".to_string()
                } else {
                    available_kinds
                        .iter()
                        .map(|kind| kind.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let speeds = if available_speeds.is_empty() {
                    "none".to_string()
                } else {
                    available_speeds
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                write!(
                    f,
                    "no multi-speed family for this equipment and rating kind; \
                     available kinds: {kinds}; available speed counts: {speeds}"
                )
            }
            MultispeedResolveError::IncompatibleBracketShape => write!(
                f,
                "interpolation brackets disagree on capacity ratios or SHR count"
            ),
        }
    }
}

impl std::error::Error for MultispeedResolveError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips_through_its_label() {
        for kind in HvacRatingKind::ALL {
            assert_eq!(HvacRatingKind::from_label(kind.as_str()), Some(kind));
            assert_eq!(HvacRatingKind::from_label(kind.unit_label()), Some(kind));
        }
    }

    /// Every metric serializes to its canonical uppercase wire name and
    /// deserializes back to the same variant, and a rating round-trips as
    /// `{ "kind", "value" }`.
    #[test]
    fn rating_kind_and_rating_round_trip_through_serde() {
        for kind in HvacRatingKind::ALL {
            let encoded = serde_json::to_value(kind).expect("kind serializes");
            let decoded: HvacRatingKind =
                serde_json::from_value(encoded).expect("kind deserializes");
            assert_eq!(decoded, kind);
        }
        assert_eq!(
            serde_json::to_value(HvacRatingKind::KwPerTon).expect("kind serializes"),
            serde_json::json!("KW_PER_TON")
        );
        assert_eq!(
            serde_json::to_value(HvacRatingKind::Cspf).expect("kind serializes"),
            serde_json::json!("CSPF")
        );
        assert_eq!(
            serde_json::to_value(HvacRatingKind::Seer2).expect("kind serializes"),
            serde_json::json!("SEER2")
        );
        let rating = HvacRating::new(HvacRatingKind::KwPerTon, 0.5);
        let encoded = serde_json::to_value(rating).expect("rating serializes");
        assert_eq!(
            encoded,
            serde_json::json!({"kind": "KW_PER_TON", "value": 0.5})
        );
        let decoded: HvacRating = serde_json::from_value(encoded).expect("rating deserializes");
        assert_eq!(decoded, rating);
    }

    /// Unknown fields in a serialized `HvacRating` are rejected rather than
    /// silently dropped.
    #[test]
    fn rating_rejects_unknown_fields() {
        let err = serde_json::from_value::<HvacRating>(serde_json::json!({
            "kind": "SEER",
            "value": 16.0,
            "bogus": true,
        }))
        .expect_err("unknown rating field must be rejected");
        assert!(
            err.to_string().contains("unknown field"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn unknown_label_is_not_a_metric() {
        assert_eq!(HvacRatingKind::from_label("SEER3"), None);
        assert_eq!(HvacRatingKind::from_label(""), None);
    }

    #[test]
    fn combustion_metrics_use_the_fraction_clamp() {
        for kind in [HvacRatingKind::Afue, HvacRatingKind::Percent] {
            assert_eq!(
                kind.extrapolation_bounds(),
                (
                    COMBUSTION_EXTRAPOLATED_EFF_MIN,
                    COMBUSTION_EXTRAPOLATED_EFF_MAX
                )
            );
        }
        for kind in [
            HvacRatingKind::Seer,
            HvacRatingKind::Eer2,
            HvacRatingKind::Hspf,
            HvacRatingKind::Cop,
            HvacRatingKind::Cspf,
        ] {
            assert_eq!(
                kind.extrapolation_bounds(),
                (DX_EXTRAPOLATED_COP_MIN, DX_EXTRAPOLATED_COP_MAX)
            );
        }
    }

    #[test]
    fn eer2_canonicalizes_by_ducting() {
        let ducted = canonicalize_rating(HvacRatingKind::Eer2, 10.0, false);
        assert_eq!(ducted.kind, HvacRatingKind::Eer);
        assert_eq!(ducted.conversion, RatingConversion::ResnetRegression);
        assert!((ducted.value - 10.0 / 0.95).abs() < 1e-12);

        let ductless = canonicalize_rating(HvacRatingKind::Eer2, 10.0, true);
        assert_eq!(ductless.kind, HvacRatingKind::Eer);
        assert!((ductless.value - 10.0).abs() < 1e-12);
    }

    #[test]
    fn kilowatt_per_ton_inverts_exactly_to_eer() {
        let canonical = canonicalize_rating(HvacRatingKind::KwPerTon, 0.6, false);
        assert_eq!(canonical.kind, HvacRatingKind::Eer);
        assert_eq!(canonical.conversion, RatingConversion::KwPerTonExact);
        assert!((canonical.value - 20.0).abs() < 1e-12);
    }

    #[test]
    fn percent_normalizes_to_a_fraction() {
        assert!((percent_to_fraction(95.0) - 0.95).abs() < 1e-12);
        assert!((percent_to_fraction(0.95) - 0.95).abs() < 1e-12);
        assert!((percent_to_fraction(1.0) - 1.0).abs() < 1e-12);
    }

    /// A fixed-speed `CSPF` canonicalizes to the rated 35 C `EER` with the
    /// ISO 16358-1 provenance.
    #[test]
    fn cspf_canonicalizes_to_rated_eer_with_iso_provenance() {
        let canonical = canonicalize_rating(HvacRatingKind::Cspf, 5.0, false);
        assert_eq!(canonical.kind, HvacRatingKind::Eer);
        assert_eq!(canonical.conversion, RatingConversion::Iso16358FixedSpeed);
        let expected = hares_physics::hvac_ratings::iso16358_fsd_cspf_to_eer_35(5.0);
        assert!((canonical.value - expected).abs() < 1e-12);
    }

    /// The ductless variable-speed bridge canonicalizes to a `SEER` with the
    /// Park et al. (2020) provenance.
    #[test]
    fn cspf_ductless_vsd_bridge_canonicalizes_to_seer() {
        let canonical = canonicalize_cspf_ductless_vsd(5.0);
        assert_eq!(canonical.kind, HvacRatingKind::Seer);
        assert_eq!(canonical.conversion, RatingConversion::Park2020DuctlessVsd);
        let expected = hares_physics::hvac_ratings::park_2020_ductless_vsd_cspf_to_seer_ip(5.0);
        assert!((canonical.value - expected).abs() < 1e-12);
    }
}
