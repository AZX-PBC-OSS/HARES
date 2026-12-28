//! Physical property calculations for residential building energy simulation.

use hares_types::HaresError;

pub mod air_properties;
pub mod ashrae152;
pub mod biquadratic;
pub mod borehole;
pub mod constants;
pub mod duct_model;
pub mod film_coefficients;
pub mod ground;
pub mod hvac_ratings;
pub mod infiltration;
pub mod kiva_2d;
pub mod natural_ventilation;
pub mod psychrometrics;
pub mod pump;
pub mod pv_sizing;
pub mod scalar_solver;
pub mod solar;
pub mod units;
pub mod ventilation;
pub mod water_mains;
pub mod window_convection;
pub mod zip;

#[cfg(test)]
pub mod test_utils;

#[cfg(test)]
#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;

pub use constants::*;
pub use duct_model::{
    DuctAirstreamModel, DuctConditions, DuctErBackupOutcome, DuctForwardResult, DuctInverseOutcome,
    DuctInverseSolution, DuctOperation, DuctSensibleResponse, DuctStage, DuctStepContext,
    LinearAirstreamModel, MechanicalVentilationDirection, PreparedDuctStage,
    linear_plf_sensible_critical_points,
};
pub use hvac_ratings::*;
pub use kiva_2d::{
    DailyWeather, FoundationFace, FoundationFaceBoundary, FoundationInsulation, GradeForcing,
    GradeProperties, GroundDomain2D, GroundDomain2DConfig, GroundDomainState, HarmonicWeather,
    InitializationMode, InitializationReport, Kiva2DError, StepOutcome, WeatherHistory,
    WeatherHistoryInitialization,
};

/// The residential electrical service domain types, re-exported so the
/// physics crate's service-aware sizing can name them without a direct
/// dependency edge change (the DAG stays acyclic: `hares-types` is the
/// leaf, `hares-physics` re-exports).
pub use hares_types::electrical_service::{
    AmpacityStandard, BusbarRule, ElectricalService, ElectricalStandard, ServicePhase,
};

/// Verify that a specific heat value is physically plausible for building
/// materials (100-3000 J/(kg·K)).  Values outside this range indicate either
/// unit confusion (kJ vs J) or data corruption.
///
/// Range derived from ASHRAE HoF 2021 Ch.26 material properties table:
/// common structural materials span ~450 J/(kg·K) (steel) to
/// ~2400 J/(kg·K) (wood).  100-3000 J/(kg·K) provides a generous margin
/// that catches kJ/kg-K values mistakenly entered as J/kg-K (1000× off).
///
/// Unconditional in every build profile: the value is user input, so a
/// violation is a typed error at material parse and build.
pub fn check_specific_heat_plausible(cp: f64, material_name: &str) -> Result<(), HaresError> {
    if !(100.0..=3000.0).contains(&cp) {
        return Err(HaresError::Physics(format!(
            "Implausible specific heat {cp} J/kg-K for material '{material_name}': possible unit mismatch"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specific_heat_in_range_passes() {
        // Gypsum board (ASHRAE HoF 2021 Ch.26 Table 4)
        check_specific_heat_plausible(837.0, "gypsum board").unwrap();
        // Concrete (typical)
        check_specific_heat_plausible(880.0, "concrete").unwrap();
        // Wood (typical)
        check_specific_heat_plausible(1200.0, "wood").unwrap();
    }

    #[test]
    fn specific_heat_below_minimum_is_an_error() {
        let result = check_specific_heat_plausible(50.0, "test material");
        assert!(result.is_err(), "50 J/kg-K is below the plausible range");
    }

    #[test]
    fn specific_heat_above_maximum_is_an_error() {
        let result = check_specific_heat_plausible(5000.0, "test material");
        assert!(result.is_err(), "5000 J/kg-K is above the plausible range");
    }

    #[test]
    fn specific_heat_at_kj_scale_is_an_error() {
        // 837400 J/kg-K would be 837.4 kJ/kg-K, the kind of unit mismatch
        // this check is designed to catch.
        let result = check_specific_heat_plausible(837_400.0, "gypsum (kJ mistaken as J)");
        assert!(result.is_err(), "kJ-scale values must be a typed error");
    }

    #[test]
    fn specific_heat_at_boundaries_passes() {
        // Lower bound
        check_specific_heat_plausible(100.0, "lower bound material").unwrap();
        // Upper bound
        check_specific_heat_plausible(3000.0, "upper bound material").unwrap();
    }

    #[test]
    fn specific_heat_zero_is_an_error() {
        // 0 is below the plausible range; callers should skip the check
        // when zero is intentionally used for massless layers.
        let result = check_specific_heat_plausible(0.0, "massless layer");
        assert!(result.is_err(), "zero specific heat must be a typed error");
    }
}
