//! HPXML mechanical-ventilation fan resolution.
//!
//! Reads a `<VentilationFan>`'s type, rated airflow, fan power, and the four
//! HVI/CSA C439 recovery-efficiency elements, enforces the OpenStudio-HPXML
//! per-metric rating rules at the HPXML boundary, and derives the core
//! sensible and latent effectiveness through
//! [`hares_physics::ventilation::derive_hrv_erv_effectiveness`].
//!
//! The rating rules are independent across the sensible and total axes: an
//! HRV declares exactly one sensible rating and no total rating, an ERV
//! declares exactly one of each, and a fan with no heat-recovery core
//! declares none. Every rating is read unconditionally so the parser's
//! declared-element coverage sees the reads even when a fan omits them.

use hares_physics::constants::CFM_TO_M3_S;
use hares_physics::ventilation::{
    DerivedRecoveryEffectiveness, RecoveryDerivationError, SensibleRecoveryRating,
    TotalRecoveryRating, derive_hrv_erv_effectiveness,
};
use hares_types::Warning;

use super::HpxmlError;
use super::building::XmlNode;
use super::elements::{
    ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY, ADJUSTED_TOTAL_RECOVERY_EFFICIENCY, FAN_POWER, FAN_TYPE,
    HOURS_IN_OPERATION, HpxmlElement, RATED_FLOW_RATE, SENSIBLE_RECOVERY_EFFICIENCY,
    TOTAL_RECOVERY_EFFICIENCY,
};
use super::xml_helpers::{child_f64, child_text, element_id};

/// The system-kind label the recovery errors carry.
const SYSTEM_KIND: &str = "Ventilation Fan";

/// The mechanical ventilation fan kinds an HPXML `<FanType>` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FanKind {
    /// A one-directional exhaust fan.
    ExhaustOnly,
    /// A one-directional supply fan.
    SupplyOnly,
    /// A whole-house fan.
    WholeHouseFan,
    /// A balanced supply/exhaust fan with no heat-recovery core.
    Balanced,
    /// A heat recovery ventilator: sensible recovery only.
    Hrv,
    /// An energy recovery ventilator: sensible and latent recovery.
    Erv,
    /// An absent or unrecognized `<FanType>`: the parser falls back to the
    /// HRV ventilation type with a warning and permits no recovery rating.
    Unrecognized,
}

impl FanKind {
    /// Classify a trimmed, ASCII-lowercased `<FanType>` value.
    pub(super) fn classify(fan_type_lower: &str) -> Self {
        match fan_type_lower {
            "exhaust only" => Self::ExhaustOnly,
            // A central fan integrated supply is a supply fan with no
            // heat-recovery core, so it behaves like a supply-only fan.
            "supply only" | "central fan integrated supply" => Self::SupplyOnly,
            "whole house fan" => Self::WholeHouseFan,
            "balanced" => Self::Balanced,
            "heat recovery ventilator" => Self::Hrv,
            "energy recovery ventilator" => Self::Erv,
            _ => Self::Unrecognized,
        }
    }

    /// The `ventilation_type` string the equipment parses.
    pub(super) fn ventilation_type(self) -> &'static str {
        match self {
            Self::ExhaustOnly | Self::WholeHouseFan => "exhaust_fan",
            Self::SupplyOnly => "supply only",
            Self::Balanced => "balanced",
            Self::Hrv | Self::Unrecognized => "hrv",
            Self::Erv => "erv",
        }
    }

    /// Whether the fan exchanges supply and exhaust air, for the envelope's
    /// recovery gate.
    pub(super) fn is_balanced(self) -> bool {
        match self {
            Self::ExhaustOnly | Self::SupplyOnly | Self::WholeHouseFan | Self::Unrecognized => {
                false
            }
            Self::Balanced | Self::Hrv | Self::Erv => true,
        }
    }

    /// Default fan power per CFM when `<FanPower>` is absent.
    ///
    /// Uses HARES's established defaults by fan type: `0.35` W/CFM for exhaust,
    /// supply, and unrecognized fans; `0.1` W/CFM for whole-house fans; and
    /// `1.0` W/CFM for balanced, HRV, and ERV fans per ANSI/RESNET 301 (unlike
    /// OCHRE, which uses `0.7` W/CFM for balanced fans).
    pub(super) fn default_w_per_cfm(self) -> f64 {
        match self {
            Self::ExhaustOnly | Self::SupplyOnly | Self::Unrecognized => 0.35,
            Self::WholeHouseFan => 0.1,
            Self::Balanced | Self::Hrv | Self::Erv => 1.0,
        }
    }

    /// A short article-and-noun description for the recovery-rejection
    /// reason.
    fn describe(self) -> &'static str {
        match self {
            Self::ExhaustOnly => "an exhaust-only",
            Self::SupplyOnly => "a supply-only",
            Self::WholeHouseFan => "a whole-house",
            Self::Balanced => "a balanced",
            Self::Hrv => "an HRV",
            Self::Erv => "an ERV",
            Self::Unrecognized => "an unrecognized",
        }
    }
}

/// The ventilation fan fields the resolver reads from one `<VentilationFan>`.
#[derive(Debug)]
pub(super) struct ResolvedVentilationFan {
    /// The classified fan kind.
    pub(super) kind: FanKind,
    /// Rated airflow in SI, absent when the document omits `<RatedFlowRate>`.
    pub(super) flow_rate_m3_s: Option<f64>,
    /// Rated total fan power in W, absent only when both `<FanPower>` and
    /// `<RatedFlowRate>` are absent.
    pub(super) fan_power_w: Option<f64>,
    /// Explicit sensible effectiveness: derived for HRV/ERV, `0.0` for a
    /// balanced fan, and `None` for a fan with no heat-recovery core.
    pub(super) sensible_effectiveness: Option<f64>,
    /// Explicit latent effectiveness: derived for ERV, `0.0` for HRV and a
    /// balanced fan, and `None` for a fan with no heat-recovery core.
    pub(super) latent_effectiveness: Option<f64>,
    /// Daily hours of operation.
    pub(super) hours_in_operation: Option<f64>,
}

/// Resolve one `<VentilationFan>` into the fields the typed ventilation
/// config carries, deriving recovery effectiveness and emitting structured
/// warnings for unrecognized fan types and physically inconsistent ratings.
///
/// # Errors
///
/// A malformed, non-finite, or out-of-range recovery rating, a rating on a
/// fan with no heat-recovery core, a missing or duplicated rating on an
/// HRV/ERV, a missing `RatedFlowRate` on an HRV/ERV, or a rating pair the
/// physics kernel rejects.
pub(super) fn resolve_ventilation_fan(
    fan: &XmlNode,
    warnings: &mut Vec<Warning>,
) -> Result<ResolvedVentilationFan, HpxmlError> {
    let flow_cfm = child_f64(fan, &RATED_FLOW_RATE)?;
    let fan_type_str = child_text(fan, &FAN_TYPE);
    let fan_type_lower = fan_type_str.as_deref().unwrap_or("").to_ascii_lowercase();
    let fan_type_label = fan_type_str.as_deref().unwrap_or("<absent>");
    let flow_m3_s = flow_cfm.map(|cfm| cfm * CFM_TO_M3_S);
    let kind = FanKind::classify(&fan_type_lower);

    if kind == FanKind::Unrecognized {
        tracing::warn!(
            fan_type = %fan_type_lower,
            "Unrecognized FanType; defaulting ventilation type to 'hrv'"
        );
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "Ventilation fan type '{fan_type_label}' is not recognized; \
                 defaulting ventilation type to 'hrv'"
            ),
        ));
    }

    let fan_power_w = match child_f64(fan, &FAN_POWER)? {
        Some(power_w) => Some(power_w),
        None => match flow_cfm {
            Some(cfm) => {
                if kind == FanKind::Unrecognized {
                    tracing::warn!(
                        fan_type = %fan_type_lower,
                        "Unrecognized FanType; defaulting to 0.35 W/CFM (exhaust/supply default)"
                    );
                    warnings.push(Warning::new(
                        "hpxml",
                        format!(
                            "Ventilation fan type '{fan_type_label}' is not recognized; \
                             defaulting to 0.35 W/CFM (exhaust/supply default)"
                        ),
                    ));
                }
                Some(cfm * kind.default_w_per_cfm())
            }
            None => None,
        },
    };

    let (sensible_effectiveness, latent_effectiveness) =
        resolve_recovery_effectiveness(fan, kind, flow_cfm, fan_power_w, warnings)?;

    Ok(ResolvedVentilationFan {
        kind,
        flow_rate_m3_s: flow_m3_s,
        fan_power_w,
        sensible_effectiveness,
        latent_effectiveness,
        hours_in_operation: child_f64(fan, &HOURS_IN_OPERATION)?,
    })
}

/// The four recovery-efficiency ratings a `<VentilationFan>` declares.
#[derive(Debug, Clone, Copy)]
struct RecoveryRatings {
    sensible: Option<f64>,
    adjusted_sensible: Option<f64>,
    total: Option<f64>,
    adjusted_total: Option<f64>,
}

impl RecoveryRatings {
    /// Read all four recovery elements, absent or not, so the declared
    /// elements' coverage and the per-metric rules see every read.
    fn read(fan: &XmlNode) -> Result<Self, HpxmlError> {
        Ok(Self {
            sensible: read_rating(fan, &SENSIBLE_RECOVERY_EFFICIENCY)?,
            adjusted_sensible: read_rating(fan, &ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY)?,
            total: read_rating(fan, &TOTAL_RECOVERY_EFFICIENCY)?,
            adjusted_total: read_rating(fan, &ADJUSTED_TOTAL_RECOVERY_EFFICIENCY)?,
        })
    }

    /// Every present `(element, value)` pair, in element order.
    fn present(&self) -> impl Iterator<Item = (&'static HpxmlElement, f64)> {
        [
            (&SENSIBLE_RECOVERY_EFFICIENCY, self.sensible),
            (
                &ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY,
                self.adjusted_sensible,
            ),
            (&TOTAL_RECOVERY_EFFICIENCY, self.total),
            (&ADJUSTED_TOTAL_RECOVERY_EFFICIENCY, self.adjusted_total),
        ]
        .into_iter()
        .filter_map(|(element, value)| value.map(|value| (element, value)))
    }

    /// The first present total-axis `(element, value)` pair.
    fn first_total(&self) -> Option<(&'static HpxmlElement, f64)> {
        [
            (&TOTAL_RECOVERY_EFFICIENCY, self.total),
            (&ADJUSTED_TOTAL_RECOVERY_EFFICIENCY, self.adjusted_total),
        ]
        .into_iter()
        .find_map(|(element, value)| value.map(|value| (element, value)))
    }
}

/// Resolve the sensible and latent effectiveness a fan's declared ratings
/// imply, enforcing the per-metric rules for its kind.
fn resolve_recovery_effectiveness(
    fan: &XmlNode,
    kind: FanKind,
    flow_cfm: Option<f64>,
    fan_power_w: Option<f64>,
    warnings: &mut Vec<Warning>,
) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    let ratings = RecoveryRatings::read(fan)?;
    let system_id = element_id(fan).unwrap_or_else(|| "unknown".to_string());

    for (element, value) in ratings.present() {
        validate_rating(element, value, &system_id)?;
    }

    if !matches!(kind, FanKind::Hrv | FanKind::Erv) {
        if let Some((element, value)) = ratings.present().next() {
            return Err(HpxmlError::InvalidField {
                path: element.name,
                system_kind: SYSTEM_KIND,
                system_id,
                value_received: value.to_string(),
                reason: format!(
                    "{} fan has no heat-recovery core and must not declare a recovery efficiency",
                    kind.describe()
                )
                .into(),
            });
        }
        return Ok(if kind == FanKind::Balanced {
            (Some(0.0), Some(0.0))
        } else {
            (None, None)
        });
    }

    let (sensible_element, sensible_value, sensible) = select_sensible(&ratings, &system_id)?;
    let (total_info, total) = if kind == FanKind::Hrv {
        if let Some((element, value)) = ratings.first_total() {
            return Err(HpxmlError::InvalidField {
                path: element.name,
                system_kind: SYSTEM_KIND,
                system_id,
                value_received: value.to_string(),
                reason: "a heat recovery ventilator has no latent recovery axis and must not \
                         declare a total recovery efficiency"
                    .into(),
            });
        }
        (None, None)
    } else {
        let (element, value, rating) = select_total(&ratings, &system_id)?;
        (Some((element, value)), Some(rating))
    };

    let Some(flow_cfm) = flow_cfm else {
        return Err(HpxmlError::InvalidField {
            path: RATED_FLOW_RATE.name,
            system_kind: SYSTEM_KIND,
            system_id,
            value_received: "<absent>".to_string(),
            reason: "an HRV or ERV must declare RatedFlowRate so recovery effectiveness can be \
                     derived"
                .into(),
        });
    };

    let flow_m3_s = flow_cfm * CFM_TO_M3_S;
    let derived =
        derive_hrv_erv_effectiveness(sensible, total, flow_m3_s, fan_power_w.unwrap_or(0.0))
            .map_err(|err| {
                map_derivation_error(
                    &err,
                    &system_id,
                    flow_cfm,
                    sensible_element,
                    sensible_value,
                    total_info,
                )
            })?;

    emit_anomaly_warnings(
        &derived,
        sensible_value,
        total_info.map(|(_, value)| value),
        &system_id,
        warnings,
    );

    Ok((Some(derived.sensible), Some(derived.latent)))
}

/// Attribute a physics-kernel [`RecoveryDerivationError`] to the offending
/// HPXML element path and received value.
fn map_derivation_error(
    err: &RecoveryDerivationError,
    system_id: &str,
    flow_cfm: f64,
    sensible_element: &'static HpxmlElement,
    sensible_value: f64,
    total_info: Option<(&'static HpxmlElement, f64)>,
) -> HpxmlError {
    let pair_attribution = || match total_info {
        Some((total_element, total_value)) => (
            recovery_pair_path(sensible_element, total_element),
            format!("{sensible_value}/{total_value}"),
        ),
        None => (sensible_element.name, sensible_value.to_string()),
    };

    let (path, value_received, reason) = match err {
        RecoveryDerivationError::NegativeFlowRate { .. } => (
            RATED_FLOW_RATE.name,
            flow_cfm.to_string(),
            format!("invalid ventilation input for recovery derivation: {err}"),
        ),
        RecoveryDerivationError::NegativeFanPower { total_fan_power_w } => (
            FAN_POWER.name,
            total_fan_power_w.to_string(),
            format!("invalid ventilation input for recovery derivation: {err}"),
        ),
        RecoveryDerivationError::NonFiniteInput { field, value } => {
            let path = match *field {
                "flow rate" => RATED_FLOW_RATE.name,
                "total fan power" => FAN_POWER.name,
                "sensible recovery efficiency" => SENSIBLE_RECOVERY_EFFICIENCY.name,
                "adjusted sensible recovery efficiency" => {
                    ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY.name
                }
                "total recovery efficiency" => TOTAL_RECOVERY_EFFICIENCY.name,
                "adjusted total recovery efficiency" => ADJUSTED_TOTAL_RECOVERY_EFFICIENCY.name,
                _ => sensible_element.name,
            };
            (
                path,
                value.to_string(),
                format!("invalid ventilation input for recovery derivation: {err}"),
            )
        }
        RecoveryDerivationError::SensibleEffectivenessOutOfRange { .. } => (
            sensible_element.name,
            sensible_value.to_string(),
            format!("recovery ratings are physically inconsistent: {err}"),
        ),
        RecoveryDerivationError::TotalEffectivenessOutOfRange { .. } => {
            let (path, value_received) = match total_info {
                Some((total_element, total_value)) => (total_element.name, total_value.to_string()),
                None => (TOTAL_RECOVERY_EFFICIENCY.name, "<absent>".to_string()),
            };
            (
                path,
                value_received,
                format!("recovery ratings are physically inconsistent: {err}"),
            )
        }
        RecoveryDerivationError::LatentEffectivenessExceedsOne { .. } => {
            let (path, value_received) = pair_attribution();
            (
                path,
                value_received,
                format!("recovery ratings are physically inconsistent: {err}"),
            )
        }
        _ => {
            let (path, value_received) = pair_attribution();
            (
                path,
                value_received,
                format!("recovery effectiveness derivation failed: {err}"),
            )
        }
    };

    HpxmlError::InvalidField {
        path,
        system_kind: SYSTEM_KIND,
        system_id: system_id.to_string(),
        value_received,
        reason: reason.into(),
    }
}

/// Static element-pair path for errors caused by the combined sensible and
/// total recovery ratings.
fn recovery_pair_path(
    sensible_element: &'static HpxmlElement,
    total_element: &'static HpxmlElement,
) -> &'static str {
    match (sensible_element.name, total_element.name) {
        ("SensibleRecoveryEfficiency", "TotalRecoveryEfficiency") => {
            "SensibleRecoveryEfficiency/TotalRecoveryEfficiency"
        }
        ("SensibleRecoveryEfficiency", "AdjustedTotalRecoveryEfficiency") => {
            "SensibleRecoveryEfficiency/AdjustedTotalRecoveryEfficiency"
        }
        ("AdjustedSensibleRecoveryEfficiency", "TotalRecoveryEfficiency") => {
            "AdjustedSensibleRecoveryEfficiency/TotalRecoveryEfficiency"
        }
        ("AdjustedSensibleRecoveryEfficiency", "AdjustedTotalRecoveryEfficiency") => {
            "AdjustedSensibleRecoveryEfficiency/AdjustedTotalRecoveryEfficiency"
        }
        _ => "SensibleRecoveryEfficiency/TotalRecoveryEfficiency",
    }
}

/// Read a present recovery rating, rejecting malformed or non-finite text
/// with an `InvalidField` naming the element and raw value, so an unusable
/// rating never reads as absent. Repeated elements also fail rather than
/// silently selecting the first. The underlying parse failure is carried in
/// the reason.
fn read_rating(fan: &XmlNode, element: &'static HpxmlElement) -> Result<Option<f64>, HpxmlError> {
    let rating = child_f64(fan, element).map_err(|err| HpxmlError::InvalidField {
        path: element.name,
        system_kind: SYSTEM_KIND,
        system_id: element_id(fan).unwrap_or_else(|| "unknown".to_string()),
        value_received: fan
            .child(element)
            .map(|child| child.text.trim().to_string())
            .unwrap_or_default(),
        reason: format!("a recovery efficiency must be a finite number: {err}").into(),
    })?;
    let occurrences = fan.children_named(element).count();
    if occurrences > 1 {
        return Err(HpxmlError::InvalidField {
            path: element.name,
            system_kind: SYSTEM_KIND,
            system_id: element_id(fan).unwrap_or_else(|| "unknown".to_string()),
            value_received: rating.map_or_else(String::new, |value| value.to_string()),
            reason: format!(
                "a recovery efficiency element must appear at most once; found {occurrences}"
            )
            .into(),
        });
    }
    Ok(rating)
}

/// Reject a present recovery rating outside `(0.0, 1.0]`.
fn validate_rating(
    element: &'static HpxmlElement,
    value: f64,
    system_id: &str,
) -> Result<(), HpxmlError> {
    if value > 0.0 && value <= 1.0 {
        return Ok(());
    }
    Err(HpxmlError::InvalidField {
        path: element.name,
        system_kind: SYSTEM_KIND,
        system_id: system_id.to_string(),
        value_received: value.to_string(),
        reason: "a recovery efficiency must be greater than 0 and at most 1".into(),
    })
}

/// Select the single sensible rating an HRV or ERV declares.
fn select_sensible(
    ratings: &RecoveryRatings,
    system_id: &str,
) -> Result<(&'static HpxmlElement, f64, SensibleRecoveryRating), HpxmlError> {
    match (ratings.sensible, ratings.adjusted_sensible) {
        (Some(sre), None) => Ok((
            &SENSIBLE_RECOVERY_EFFICIENCY,
            sre,
            SensibleRecoveryRating::Sre(sre),
        )),
        (None, Some(asre)) => Ok((
            &ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY,
            asre,
            SensibleRecoveryRating::Asre(asre),
        )),
        (Some(_), Some(asre)) => Err(HpxmlError::InvalidField {
            path: ADJUSTED_SENSIBLE_RECOVERY_EFFICIENCY.name,
            system_kind: SYSTEM_KIND,
            system_id: system_id.to_string(),
            value_received: asre.to_string(),
            reason: "must not be combined with SensibleRecoveryEfficiency; declare exactly one \
                     sensible recovery rating"
                .into(),
        }),
        (None, None) => Err(HpxmlError::InvalidField {
            path: SENSIBLE_RECOVERY_EFFICIENCY.name,
            system_kind: SYSTEM_KIND,
            system_id: system_id.to_string(),
            value_received: "<absent>".to_string(),
            reason: "an HRV or ERV must declare exactly one of SensibleRecoveryEfficiency or \
                     AdjustedSensibleRecoveryEfficiency"
                .into(),
        }),
    }
}

/// Select the single total rating an ERV declares.
fn select_total(
    ratings: &RecoveryRatings,
    system_id: &str,
) -> Result<(&'static HpxmlElement, f64, TotalRecoveryRating), HpxmlError> {
    match (ratings.total, ratings.adjusted_total) {
        (Some(tre), None) => Ok((
            &TOTAL_RECOVERY_EFFICIENCY,
            tre,
            TotalRecoveryRating::Tre(tre),
        )),
        (None, Some(atre)) => Ok((
            &ADJUSTED_TOTAL_RECOVERY_EFFICIENCY,
            atre,
            TotalRecoveryRating::Atre(atre),
        )),
        (Some(_), Some(atre)) => Err(HpxmlError::InvalidField {
            path: ADJUSTED_TOTAL_RECOVERY_EFFICIENCY.name,
            system_kind: SYSTEM_KIND,
            system_id: system_id.to_string(),
            value_received: atre.to_string(),
            reason: "must not be combined with TotalRecoveryEfficiency; declare exactly one \
                     total recovery rating"
                .into(),
        }),
        (None, None) => Err(HpxmlError::InvalidField {
            path: TOTAL_RECOVERY_EFFICIENCY.name,
            system_kind: SYSTEM_KIND,
            system_id: system_id.to_string(),
            value_received: "<absent>".to_string(),
            reason: "an energy recovery ventilator must declare exactly one of \
                     TotalRecoveryEfficiency or AdjustedTotalRecoveryEfficiency"
                .into(),
        }),
    }
}

/// Emit structured warnings for a latent effectiveness clamped up from a
/// negative value or an unusually low total-to-sensible rating ratio.
fn emit_anomaly_warnings(
    derived: &DerivedRecoveryEffectiveness,
    sensible_value: f64,
    total_value: Option<f64>,
    system_id: &str,
    warnings: &mut Vec<Warning>,
) {
    if derived.latent_clamped_zero {
        tracing::warn!(
            system_id,
            "ventilation recovery ratings imply negative latent effectiveness; clamped to zero"
        );
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "Ventilation fan '{system_id}' recovery ratings imply a negative latent \
                 effectiveness; clamped to zero (the sensible and total ratings are \
                 physically inconsistent)"
            ),
        ));
    }
    if let Some(total_value) = total_value
        && total_value < 0.5 * sensible_value
    {
        tracing::warn!(
            system_id,
            total_value,
            sensible_value,
            "ventilation total recovery efficiency is below half its sensible recovery efficiency"
        );
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "Ventilation fan '{system_id}' total recovery efficiency {total_value} is below \
                 half its sensible recovery efficiency {sensible_value}; verify the rating pair"
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;

    /// The HVI/CSA C439 oracle airflow of 110 CFM in SI.
    const ORACLE_FLOW_M3_S: f64 = 110.0 * CFM_TO_M3_S;

    fn fan(xml: &str) -> XmlNode {
        parse_xml_document(&format!("<VentilationFan>{xml}</VentilationFan>"))
            .expect("the fan fragment parses")
    }

    fn resolve(xml: &str) -> Result<(ResolvedVentilationFan, Vec<Warning>), HpxmlError> {
        let node = fan(xml);
        let mut warnings = Vec::new();
        let resolved = resolve_ventilation_fan(&node, &mut warnings)?;
        Ok((resolved, warnings))
    }

    fn resolve_err(xml: &str) -> HpxmlError {
        let node = fan(xml);
        let mut warnings = Vec::new();
        resolve_ventilation_fan(&node, &mut warnings).expect_err("the fan must be rejected")
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn erv_sre_tre_derives_the_hvi_c439_effectiveness() {
        let (resolved, warnings) = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
        )
        .expect("a valid ERV resolves");
        assert_eq!(resolved.kind, FanKind::Erv);
        assert_eq!(resolved.kind.ventilation_type(), "erv");
        assert!(resolved.kind.is_balanced());
        approx(resolved.flow_rate_m3_s.unwrap(), ORACLE_FLOW_M3_S);
        assert_eq!(resolved.fan_power_w, Some(60.0));
        approx(
            resolved.sensible_effectiveness.unwrap(),
            0.734_613_418_514_561_1,
        );
        approx(
            resolved.latent_effectiveness.unwrap(),
            0.405_611_383_203_274_4,
        );
        assert!(warnings.is_empty(), "got {warnings:?}");
    }

    #[test]
    fn erv_asre_atre_derives_the_adjusted_effectiveness() {
        let (resolved, warnings) = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
             <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
        )
        .expect("a valid ERV resolves");
        approx(
            resolved.sensible_effectiveness.unwrap(),
            0.769_703_585_396_442_8,
        );
        approx(
            resolved.latent_effectiveness.unwrap(),
            0.422_303_719_090_310_17,
        );
        assert!(warnings.is_empty(), "got {warnings:?}");
    }

    #[test]
    fn erv_mixed_rating_forms_resolve() {
        let sre_atre = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
             <AdjustedTotalRecoveryEfficiency>0.48</AdjustedTotalRecoveryEfficiency>",
        )
        .expect("SRE with ATRE is a supported pairing");
        let asre_tre = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.526</TotalRecoveryEfficiency>",
        )
        .expect("ASRE with TRE is a supported pairing");
        approx(
            sre_atre.0.sensible_effectiveness.unwrap(),
            0.734_613_418_514_561_1,
        );
        approx(
            sre_atre.0.latent_effectiveness.unwrap(),
            0.370_618_261_958_405_8,
        );
        approx(
            asre_tre.0.sensible_effectiveness.unwrap(),
            0.769_703_585_396_442_8,
        );
        approx(
            asre_tre.0.latent_effectiveness.unwrap(),
            0.458_394_617_577_785_1,
        );
    }

    #[test]
    fn hrv_sensible_rating_has_zero_latent_effectiveness() {
        for (element, value, expected_sensible) in [
            ("SensibleRecoveryEfficiency", 0.72, 0.734_613_418_514_561_1),
            (
                "AdjustedSensibleRecoveryEfficiency",
                0.79,
                0.769_703_585_396_442_8,
            ),
        ] {
            let (resolved, warnings) = resolve(&format!(
                "<FanType>heat recovery ventilator</FanType>\
                 <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
                 <{element}>{value}</{element}>"
            ))
            .unwrap_or_else(|err| panic!("{element}: {err}"));
            assert_eq!(resolved.kind, FanKind::Hrv);
            assert_eq!(resolved.kind.ventilation_type(), "hrv");
            approx(resolved.sensible_effectiveness.unwrap(), expected_sensible);
            assert_eq!(resolved.latent_effectiveness, Some(0.0));
            assert!(warnings.is_empty(), "got {warnings:?}");
        }
    }

    #[test]
    fn omitted_fan_power_defaults_to_one_watt_per_cfm() {
        let (resolved, _) = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>75</RatedFlowRate>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
        )
        .expect("an ERV without FanPower resolves");
        assert_eq!(resolved.fan_power_w, Some(75.0));
        let expected = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            Some(TotalRecoveryRating::Tre(0.48)),
            75.0 * CFM_TO_M3_S,
            75.0,
        )
        .expect("the defaulted rated point is valid");
        approx(resolved.sensible_effectiveness.unwrap(), expected.sensible);
        approx(resolved.latent_effectiveness.unwrap(), expected.latent);
    }

    #[test]
    fn balanced_fan_maps_to_balanced_with_explicit_zero_recovery() {
        let (resolved, warnings) = resolve(
            "<FanType>balanced</FanType><RatedFlowRate>75</RatedFlowRate><FanPower>75</FanPower>",
        )
        .expect("a balanced fan resolves");
        assert_eq!(resolved.kind, FanKind::Balanced);
        assert_eq!(resolved.kind.ventilation_type(), "balanced");
        assert!(resolved.kind.is_balanced());
        assert_eq!(resolved.sensible_effectiveness, Some(0.0));
        assert_eq!(resolved.latent_effectiveness, Some(0.0));
        assert!(warnings.is_empty(), "got {warnings:?}");
    }

    #[test]
    fn coreless_fan_types_preserve_none_effectiveness() {
        for (fan_type, expected_type) in [
            ("exhaust only", "exhaust_fan"),
            ("supply only", "supply only"),
            ("central fan integrated supply", "supply only"),
            ("whole house fan", "exhaust_fan"),
        ] {
            let (resolved, warnings) = resolve(&format!(
                "<FanType>{fan_type}</FanType><RatedFlowRate>50</RatedFlowRate><FanPower>20</FanPower>"
            ))
            .unwrap_or_else(|err| panic!("{fan_type}: {err}"));
            assert_eq!(resolved.kind.ventilation_type(), expected_type);
            assert!(!resolved.kind.is_balanced());
            assert_eq!(resolved.sensible_effectiveness, None);
            assert_eq!(resolved.latent_effectiveness, None);
            assert!(warnings.is_empty(), "{fan_type}: got {warnings:?}");
        }
    }

    #[test]
    fn absent_and_unrecognized_fan_types_fall_back_to_hrv_with_warnings() {
        for (fan_type_xml, label) in [
            ("<FanType>swamp cooler</FanType>", "swamp cooler"),
            ("", "<absent>"),
        ] {
            let (resolved, warnings) =
                resolve(&format!("{fan_type_xml}<RatedFlowRate>50</RatedFlowRate>"))
                    .unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(resolved.kind, FanKind::Unrecognized);
            assert_eq!(resolved.kind.ventilation_type(), "hrv");
            assert!(!resolved.kind.is_balanced());
            assert_eq!(resolved.sensible_effectiveness, None);
            assert_eq!(resolved.latent_effectiveness, None);
            assert_eq!(resolved.fan_power_w, Some(17.5));
            assert_eq!(warnings.len(), 2, "{label}: got {warnings:?}");
        }
    }

    #[test]
    fn duplicate_sensible_ratings_are_rejected() {
        let err = resolve_err(
            "<FanType>heat recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
             <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>",
        );
        assert!(
            matches!(err, HpxmlError::InvalidField { path, .. } if path == "AdjustedSensibleRecoveryEfficiency"),
            "got {err:?}"
        );
    }

    #[test]
    fn repeated_recovery_rating_elements_are_rejected() {
        for (fan_type, ratings, expected_path) in [
            (
                "heat recovery ventilator",
                "<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>",
                "SensibleRecoveryEfficiency",
            ),
            (
                "energy recovery ventilator",
                "<SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.50</TotalRecoveryEfficiency>",
                "TotalRecoveryEfficiency",
            ),
        ] {
            let err = resolve_err(&format!(
                "<FanType>{fan_type}</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>{ratings}"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, .. } if path == expected_path),
                "{fan_type}: got {err:?}"
            );
        }
    }

    #[test]
    fn duplicate_total_ratings_are_rejected() {
        let err = resolve_err(
            "<FanType>energy recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>\
             <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
        );
        assert!(
            matches!(err, HpxmlError::InvalidField { path, .. } if path == "AdjustedTotalRecoveryEfficiency"),
            "got {err:?}"
        );
    }

    #[test]
    fn missing_sensible_rating_is_rejected() {
        for fan_type in ["heat recovery ventilator", "energy recovery ventilator"] {
            let total = if fan_type.starts_with("energy") {
                "<TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>"
            } else {
                ""
            };
            let err = resolve_err(&format!(
                "<FanType>{fan_type}</FanType><RatedFlowRate>50</RatedFlowRate>{total}"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, .. } if path == "SensibleRecoveryEfficiency"),
                "{fan_type}: got {err:?}"
            );
        }
    }

    #[test]
    fn missing_total_rating_on_erv_is_rejected() {
        let err = resolve_err(
            "<FanType>energy recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
             <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>",
        );
        assert!(
            matches!(err, HpxmlError::InvalidField { path, .. } if path == "TotalRecoveryEfficiency"),
            "got {err:?}"
        );
    }

    #[test]
    fn total_rating_on_hrv_is_rejected() {
        for element in ["TotalRecoveryEfficiency", "AdjustedTotalRecoveryEfficiency"] {
            let err = resolve_err(&format!(
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <{element}>0.48</{element}>"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, .. } if path == element),
                "{element}: got {err:?}"
            );
        }
    }

    #[test]
    fn recovery_rating_on_a_coreless_fan_is_rejected() {
        for fan_type in [
            "exhaust only",
            "supply only",
            "central fan integrated supply",
            "balanced",
            "whole house fan",
            "swamp cooler",
        ] {
            let err = resolve_err(&format!(
                "<FanType>{fan_type}</FanType><RatedFlowRate>50</RatedFlowRate>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, .. } if path == "SensibleRecoveryEfficiency"),
                "{fan_type}: got {err:?}"
            );
        }
    }

    #[test]
    fn out_of_range_recovery_ratings_are_rejected() {
        for value in ["0.0", "-0.1", "1.5", "2"] {
            let err = resolve_err(&format!(
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
                 <SensibleRecoveryEfficiency>{value}</SensibleRecoveryEfficiency>"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, ref value_received, .. }
                    if path == "SensibleRecoveryEfficiency"
                        && value_received.parse::<f64>() == Ok(value.parse::<f64>().unwrap())),
                "{value}: got {err:?}"
            );
        }
    }

    #[test]
    fn one_recovery_rating_is_accepted_when_the_derivation_is_physical() {
        let (resolved, warnings) = resolve(
            "<FanType>heat recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>0</FanPower>\
             <AdjustedSensibleRecoveryEfficiency>1.0</AdjustedSensibleRecoveryEfficiency>",
        )
        .expect("one is an inclusive recovery-rating boundary");
        approx(resolved.sensible_effectiveness.unwrap(), 1.0);
        assert_eq!(resolved.latent_effectiveness, Some(0.0));
        assert!(warnings.is_empty(), "got {warnings:?}");
    }

    #[test]
    fn malformed_or_non_finite_recovery_ratings_fail_closed() {
        for value in ["abc", "NaN", "Inf", "-Inf"] {
            let err = resolve_err(&format!(
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>50</RatedFlowRate>\
                 <SensibleRecoveryEfficiency>{value}</SensibleRecoveryEfficiency>"
            ));
            assert!(
                matches!(err, HpxmlError::InvalidField { path, ref value_received, .. }
                    if path == "SensibleRecoveryEfficiency" && value_received == value),
                "{value}: got {err:?}"
            );
        }
    }

    #[test]
    fn missing_rated_flow_rate_on_hrv_or_erv_fails_closed() {
        for (label, xml) in [
            (
                "hrv_sre",
                "<FanType>heat recovery ventilator</FanType>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>",
            ),
            (
                "hrv_asre_with_power",
                "<FanType>heat recovery ventilator</FanType><FanPower>60</FanPower>\
                 <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>",
            ),
            (
                "erv_sre_tre",
                "<FanType>energy recovery ventilator</FanType>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
            ),
            (
                "erv_asre_atre_with_power",
                "<FanType>energy recovery ventilator</FanType><FanPower>60</FanPower>\
                 <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>\
                 <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>",
            ),
        ] {
            let err = resolve_err(xml);
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path,
                        ref value_received,
                        ..
                    } if path == "RatedFlowRate" && value_received == "<absent>"
                ),
                "{label}: expected InvalidField on absent RatedFlowRate, got {err:?}"
            );
        }
    }

    #[test]
    fn physically_impossible_rating_pair_is_rejected() {
        // A low sensible rating against a high total rating drives the outlet
        // humidity ratio below the exhaust stream.
        let err = resolve_err(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <SensibleRecoveryEfficiency>0.1</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.95</TotalRecoveryEfficiency>",
        );
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path,
                    ref value_received,
                    ref reason,
                    ..
                } if path == "SensibleRecoveryEfficiency/TotalRecoveryEfficiency"
                    && value_received == "0.1/0.95"
                    && reason.contains("physically inconsistent")
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn derivation_errors_attribute_the_offending_field_and_value() {
        for (label, xml, expected_path, expected_value) in [
            (
                "negative_flow_hrv",
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>-50</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>",
                "RatedFlowRate",
                "-50",
            ),
            (
                "negative_flow_erv",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>-50</RatedFlowRate>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
                "RatedFlowRate",
                "-50",
            ),
            (
                "negative_power_hrv",
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>-25</FanPower>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>",
                "FanPower",
                "-25",
            ),
            (
                "negative_power_erv",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>-25</FanPower>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.48</TotalRecoveryEfficiency>",
                "FanPower",
                "-25",
            ),
            (
                "sensible_out_of_range_sre",
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <SensibleRecoveryEfficiency>1.0</SensibleRecoveryEfficiency>",
                "SensibleRecoveryEfficiency",
                "1",
            ),
            (
                "sensible_out_of_range_asre",
                "<FanType>heat recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <AdjustedSensibleRecoveryEfficiency>0.01</AdjustedSensibleRecoveryEfficiency>",
                "AdjustedSensibleRecoveryEfficiency",
                "0.01",
            ),
            (
                "total_out_of_range_tre",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <SensibleRecoveryEfficiency>0.72</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>1.0</TotalRecoveryEfficiency>",
                "TotalRecoveryEfficiency",
                "1",
            ),
            (
                "latent_pair_sre_tre",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <SensibleRecoveryEfficiency>0.1</SensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.95</TotalRecoveryEfficiency>",
                "SensibleRecoveryEfficiency/TotalRecoveryEfficiency",
                "0.1/0.95",
            ),
            (
                "latent_pair_sre_atre",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <SensibleRecoveryEfficiency>0.1</SensibleRecoveryEfficiency>\
                 <AdjustedTotalRecoveryEfficiency>0.95</AdjustedTotalRecoveryEfficiency>",
                "SensibleRecoveryEfficiency/AdjustedTotalRecoveryEfficiency",
                "0.1/0.95",
            ),
            (
                "latent_pair_asre_tre",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <AdjustedSensibleRecoveryEfficiency>0.1</AdjustedSensibleRecoveryEfficiency>\
                 <TotalRecoveryEfficiency>0.95</TotalRecoveryEfficiency>",
                "AdjustedSensibleRecoveryEfficiency/TotalRecoveryEfficiency",
                "0.1/0.95",
            ),
            (
                "latent_pair_asre_atre",
                "<FanType>energy recovery ventilator</FanType><RatedFlowRate>110</RatedFlowRate>\
                 <FanPower>60</FanPower>\
                 <AdjustedSensibleRecoveryEfficiency>0.1</AdjustedSensibleRecoveryEfficiency>\
                 <AdjustedTotalRecoveryEfficiency>0.95</AdjustedTotalRecoveryEfficiency>",
                "AdjustedSensibleRecoveryEfficiency/AdjustedTotalRecoveryEfficiency",
                "0.1/0.95",
            ),
        ] {
            let err = resolve_err(xml);
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path,
                        ref value_received,
                        ..
                    } if path == expected_path && value_received == expected_value
                ),
                "{label}: expected path={expected_path} value={expected_value}, got {err:?}"
            );
        }
    }

    #[test]
    fn negative_latent_effectiveness_warns_and_clamps() {
        let (resolved, warnings) = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <SensibleRecoveryEfficiency>0.9</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.1</TotalRecoveryEfficiency>",
        )
        .expect("the rating pair is within the kernel's bounds");
        assert_eq!(resolved.latent_effectiveness, Some(0.0));
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("negative latent effectiveness")),
            "got {warnings:?}"
        );
    }

    #[test]
    fn total_below_half_sensible_warns() {
        let (resolved, warnings) = resolve(
            "<FanType>energy recovery ventilator</FanType>\
             <RatedFlowRate>110</RatedFlowRate><FanPower>60</FanPower>\
             <SensibleRecoveryEfficiency>0.5</SensibleRecoveryEfficiency>\
             <TotalRecoveryEfficiency>0.2</TotalRecoveryEfficiency>",
        )
        .expect("the rating pair is within the kernel's bounds");
        assert!(resolved.latent_effectiveness.unwrap() > 0.0);
        assert!(
            warnings.iter().any(|w| w
                .message
                .contains("below half its sensible recovery efficiency")),
            "got {warnings:?}"
        );
    }
}
