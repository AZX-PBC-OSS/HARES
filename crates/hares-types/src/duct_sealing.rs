//! Live duct-sealing updates and the resolved duct-distribution read-back.
//!
//! [`DuctSealingUpdate`] carries the optional duct-sealing fields a caller can
//! change on a live ducted HVAC unit. [`ResolvedDuctDistribution`] is the full
//! resolved distribution state read back after init, an update, or a
//! checkpoint restore.

use crate::HaresError;

/// A live duct-sealing update for one ducted HVAC unit.
///
/// Every field is optional and independent; an update with every field unset
/// is rejected. Leakage fractions are dimensionless shares in `[0.0, 1.0)`,
/// duct R-values are finite and strictly positive in m2 K/W, and the direct
/// DSE override is in `(0.0, 1.0]`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DuctSealingUpdate {
    /// Supply duct leakage fraction on a static or dynamic distribution.
    pub supply_leakage_frac: Option<f64>,
    /// Return duct leakage fraction on a static or dynamic distribution.
    pub return_leakage_frac: Option<f64>,
    /// Supply duct nominal R-value [m2 K/W]; on a dynamic-duct unit this also
    /// recomputes the supply duct conductance UA from the updated insulation.
    pub supply_r_m2_k_w: Option<f64>,
    /// Return duct nominal R-value [m2 K/W]; on a dynamic-duct unit this also
    /// recomputes the return duct conductance UA from the updated insulation.
    pub return_r_m2_k_w: Option<f64>,
    /// Explicit direct-DSE override in `(0.0, 1.0]`.
    pub dse: Option<f64>,
}

impl DuctSealingUpdate {
    /// True when the update asks for no change.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.supply_leakage_frac.is_none()
            && self.return_leakage_frac.is_none()
            && self.supply_r_m2_k_w.is_none()
            && self.return_r_m2_k_w.is_none()
            && self.dse.is_none()
    }

    /// Validates every supplied field fail-closed before anything mutates.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] for an empty update, a non-finite value, a
    /// leakage fraction outside `[0.0, 1.0)`, a non-positive R-value, or a
    /// direct DSE outside `(0.0, 1.0]`.
    pub fn validate(&self) -> Result<(), HaresError> {
        if self.is_empty() {
            return Err(HaresError::Equipment(
                "a duct sealing update must set at least one of supply_leakage_frac, \
                 return_leakage_frac, supply_r_m2_k_w, return_r_m2_k_w, or dse"
                    .to_string(),
            ));
        }
        for (name, value) in [
            ("supply_leakage_frac", self.supply_leakage_frac),
            ("return_leakage_frac", self.return_leakage_frac),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || !(0.0..1.0).contains(&value))
            {
                return Err(HaresError::Equipment(format!(
                    "duct sealing {name} must be finite and in [0.0, 1.0), got {value}"
                )));
            }
        }
        for (name, value) in [
            ("supply_r_m2_k_w", self.supply_r_m2_k_w),
            ("return_r_m2_k_w", self.return_r_m2_k_w),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "duct sealing {name} must be finite and > 0.0, got {value}"
                )));
            }
        }
        if let Some(dse) = self.dse
            && (!dse.is_finite() || !(0.0 < dse && dse <= 1.0))
        {
            return Err(HaresError::Equipment(format!(
                "duct sealing dse must be finite and in (0.0, 1.0], got {dse}"
            )));
        }
        Ok(())
    }
}

/// The resolved duct distribution tier of one HVAC unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuctDistributionMode {
    /// Pre-initializer legacy split: `1 - DSE` routes to `duct_zone_id`
    /// whenever one is configured.
    Legacy,
    /// Static or unity split with explicit fractions of gross output.
    Static,
    /// Live coupled duct model geometry with its corrected static fallback.
    Dynamic,
}

impl DuctDistributionMode {
    /// The stable lowercase read-back name: `"legacy"`, `"static"`, or
    /// `"dynamic"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Static => "static",
            Self::Dynamic => "dynamic",
        }
    }
}

/// The full resolved duct distribution read back for one HVAC unit.
///
/// `served_fraction` and `duct_loss_fraction` are the static split's direct
/// fractions (unity for a dynamic unit, whose live model computes the split
/// each step). `fallback_served_fraction` is `Some(split.served_fraction)`
/// only when a dynamic unit's ASHRAE 152 static fallback resolved successfully,
/// and `None` when that fallback is unrepresentable; it is never masked to
/// `1.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedDuctDistribution {
    /// The resolved distribution tier.
    pub mode: DuctDistributionMode,
    /// The effective distribution system efficiency the unit applies.
    pub effective_duct_dse: f64,
    /// Fraction of gross output served by the static split.
    pub served_fraction: f64,
    /// Fraction of gross output routed to the duct zone as duct loss by the
    /// static split.
    pub duct_loss_fraction: f64,
    /// Supply duct leakage fraction on the live configuration.
    pub supply_leakage_frac: f64,
    /// Return duct leakage fraction on the live configuration.
    pub return_leakage_frac: f64,
    /// Supply duct nominal R-value [m2 K/W].
    pub supply_r_m2_k_w: f64,
    /// Return duct nominal R-value [m2 K/W].
    pub return_r_m2_k_w: f64,
    /// Supply duct conductance UA [W/K].
    pub supply_ua_w_k: f64,
    /// Return duct conductance UA [W/K].
    pub return_ua_w_k: f64,
    /// The dynamic model's ASHRAE 152 fallback served fraction when the
    /// fallback resolved, `None` when it is unrepresentable or the unit is not
    /// dynamic.
    pub fallback_served_fraction: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> DuctSealingUpdate {
        DuctSealingUpdate {
            supply_leakage_frac: Some(0.05),
            ..DuctSealingUpdate::default()
        }
    }

    #[test]
    fn empty_update_is_rejected() {
        let err = DuctSealingUpdate::default()
            .validate()
            .expect_err("an empty update must be rejected");
        assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
        assert!(err.to_string().contains("at least one"));
    }

    #[test]
    fn leakage_must_be_finite_and_below_one() {
        for bad in [f64::NAN, f64::INFINITY, -0.001, 1.0, 1.5] {
            for field in ["supply_leakage_frac", "return_leakage_frac"] {
                let mut candidate = DuctSealingUpdate::default();
                match field {
                    "supply_leakage_frac" => candidate.supply_leakage_frac = Some(bad),
                    _ => candidate.return_leakage_frac = Some(bad),
                }
                let err = candidate.validate().expect_err("leakage is out of range");
                assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
                assert!(err.to_string().contains(field), "{err}");
            }
        }
        for good in [0.0, 0.25, 0.999] {
            assert!(update().validate().is_ok());
            let candidate = DuctSealingUpdate {
                return_leakage_frac: Some(good),
                ..update()
            };
            assert!(candidate.validate().is_ok());
        }
    }

    #[test]
    fn resistance_must_be_finite_and_strictly_positive() {
        for bad in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            for field in ["supply_r_m2_k_w", "return_r_m2_k_w"] {
                let mut candidate = DuctSealingUpdate::default();
                match field {
                    "supply_r_m2_k_w" => candidate.supply_r_m2_k_w = Some(bad),
                    _ => candidate.return_r_m2_k_w = Some(bad),
                }
                let err = candidate.validate().expect_err("R-value is invalid");
                assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
                assert!(err.to_string().contains(field), "{err}");
            }
        }
        for good in [0.01, 1.0, 8.0] {
            let candidate = DuctSealingUpdate {
                supply_r_m2_k_w: Some(good),
                ..DuctSealingUpdate::default()
            };
            assert!(candidate.validate().is_ok());
        }
    }

    #[test]
    fn dse_must_be_finite_and_in_open_closed_unit_interval() {
        for bad in [f64::NAN, f64::INFINITY, 0.0, -0.1, 1.001] {
            let candidate = DuctSealingUpdate {
                dse: Some(bad),
                ..DuctSealingUpdate::default()
            };
            let err = candidate.validate().expect_err("dse is invalid");
            assert!(matches!(err, HaresError::Equipment(_)), "{err:?}");
            assert!(err.to_string().contains("dse"), "{err}");
        }
        for good in [1.0, 0.8, f64::MIN_POSITIVE] {
            let candidate = DuctSealingUpdate {
                dse: Some(good),
                ..DuctSealingUpdate::default()
            };
            assert!(candidate.validate().is_ok());
        }
    }

    #[test]
    fn duplicate_fields_independently_validate() {
        let candidate = DuctSealingUpdate {
            supply_leakage_frac: Some(0.04),
            return_leakage_frac: Some(0.02),
            supply_r_m2_k_w: Some(2.0),
            return_r_m2_k_w: Some(1.5),
            dse: Some(0.9),
        };
        assert!(!candidate.is_empty());
        assert!(candidate.validate().is_ok());
    }
}
