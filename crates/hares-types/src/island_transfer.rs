//! Island transfer policy for backup sources.
//!
//! When the utility drops, a backup source either forms its island with a
//! one-step lag ([`IslandTransfer::StepLag`], the legacy behavior: the
//! outage's first step is a dead-bus step) or transfers within the step
//! ([`IslandTransfer::Immediate`]), leaving its backed buses energized for
//! the fraction of the step after the declared switchover time. IEC
//! 62040-3:2021 Cl. 5.3.4.4 / 5.3.2 require the switchover time to be a
//! manufacturer-declared value, so it is never inferred from the UPS input
//! dependency class.

use serde::{Deserialize, Serialize};

use crate::error::HaresError;

/// How a backup source transfers onto an island when the utility drops.
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum IslandTransfer {
    /// The island forms one step after the outage (the documented legacy
    /// lag): the outage's first step is a dead-bus step.
    #[default]
    StepLag,
    /// The island forms on the outage's first step, after a declared
    /// transfer delay `switchover_ms`. The backed buses are energized for
    /// the remaining fraction `1 - switchover_ms / dt_ms` of that step.
    Immediate {
        /// The declared transfer delay in milliseconds.
        switchover_ms: f64,
    },
}

impl IslandTransfer {
    /// Builds an [`IslandTransfer::Immediate`] transfer, validating the
    /// declared delay.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when `switchover_ms` is negative or not
    /// finite.
    pub fn immediate(switchover_ms: f64) -> Result<Self, HaresError> {
        let transfer = Self::Immediate { switchover_ms };
        transfer.validate()?;
        Ok(transfer)
    }

    /// Validates the declared transfer delay: a finite, non-negative
    /// number of milliseconds. The fit within one timestep is a
    /// dwelling-assembly check, where the timestep is known.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] naming `switchover_ms` when it is negative
    /// or not finite.
    pub fn validate(self) -> Result<(), HaresError> {
        if let Self::Immediate { switchover_ms } = self
            && (!switchover_ms.is_finite() || switchover_ms < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "island transfer switchover_ms must be finite and >= 0, got {switchover_ms}"
            )));
        }
        Ok(())
    }

    /// The declared switchover delay (ms), `None` for a step-lag transfer.
    #[must_use]
    pub fn switchover_ms(self) -> Option<f64> {
        match self {
            Self::StepLag => None,
            Self::Immediate { switchover_ms } => Some(switchover_ms),
        }
    }

    /// True when the transfer forms the island on the outage's first step.
    #[must_use]
    pub fn is_immediate(self) -> bool {
        matches!(self, Self::Immediate { .. })
    }

    /// The fraction of the outage's first step this transfer keeps its
    /// backed buses energized: `0.0` for [`Self::StepLag`], and
    /// `1.0 - switchover_ms / dt_ms` for [`Self::Immediate`].
    ///
    /// Fails closed when the transfer does not complete within one
    /// timestep, naming `switchover_ms` and `dt_ms` and advising
    /// [`Self::StepLag`] or a larger timestep.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when the declared delay is invalid, the
    /// timestep is not positive and finite, or the transfer leaves no
    /// positive energized fraction in the step.
    pub fn first_step_energized_fraction(self, dt_ms: f64) -> Result<f64, HaresError> {
        self.validate()?;
        let Self::Immediate { switchover_ms } = self else {
            return Ok(0.0);
        };
        if !dt_ms.is_finite() || dt_ms <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "island transfer switchover_ms {switchover_ms} cannot be resolved against a \
                 non-positive timestep dt_ms {dt_ms}"
            )));
        }
        let fraction = 1.0 - switchover_ms / dt_ms;
        if switchover_ms >= dt_ms || fraction <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "island transfer switchover_ms {switchover_ms} does not fit in the dt_ms \
                 {dt_ms} timestep: the transfer must complete within one step; use StepLag \
                 or a larger timestep"
            )));
        }
        Ok(fraction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_lag_is_the_default_and_has_no_switchover() {
        assert_eq!(IslandTransfer::default(), IslandTransfer::StepLag);
        assert_eq!(IslandTransfer::StepLag.switchover_ms(), None);
        assert!(!IslandTransfer::StepLag.is_immediate());
        assert_eq!(
            IslandTransfer::StepLag
                .first_step_energized_fraction(60_000.0)
                .unwrap(),
            0.0
        );
    }

    #[test]
    fn immediate_validates_the_declared_delay() {
        assert!(IslandTransfer::immediate(20.0).is_ok());
        assert!(IslandTransfer::immediate(0.0).is_ok());
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = IslandTransfer::immediate(bad).expect_err("invalid delay must fail");
            assert!(err.to_string().contains("switchover_ms"), "{err}");
        }
    }

    #[test]
    fn immediate_first_step_fraction_is_one_minus_switchover_over_dt() {
        let transfer = IslandTransfer::immediate(20.0).unwrap();
        assert_eq!(
            transfer.first_step_energized_fraction(60_000.0).unwrap(),
            0.999_666_666_666_666_7
        );
    }

    #[test]
    fn serde_round_trips_step_lag_and_immediate() {
        for transfer in [
            IslandTransfer::StepLag,
            IslandTransfer::Immediate {
                switchover_ms: 20.0,
            },
        ] {
            let json = serde_json::to_string(&transfer).expect("serialize");
            let decoded: IslandTransfer = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, transfer);
        }
    }

    #[test]
    fn immediate_rejects_an_unknown_field() {
        let decoded = serde_json::from_str::<IslandTransfer>(
            r#"{"Immediate":{"switchover_ms":20.0,"extra":1.0}}"#,
        );
        assert!(decoded.is_err());
    }

    #[test]
    fn transfer_that_does_not_fit_the_timestep_fails_closed() {
        let transfer = IslandTransfer::immediate(60_000.0).unwrap();
        let err = transfer
            .first_step_energized_fraction(60_000.0)
            .expect_err("a full-step switchover must fail");
        let text = err.to_string();
        assert!(text.contains("switchover_ms"), "{text}");
        assert!(text.contains("dt_ms"), "{text}");
        assert!(text.contains("StepLag"), "{text}");
    }
}
