//! The single profile-to-solver-wiring map in `hares-core`.
//!
//! The thermal solver itself stays profile-agnostic: its hot path branches
//! only on whether metadata is empty or active. This module owns the
//! assembly-time decision that decides which metadata a profile populates,
//! and the fail-closed post-build validation and effective-physics read-back
//! that keep the requested profile and the built solver honest.

use hares_envelope::{InteriorLwrMethod, ThermalSolverConfig};
use hares_input::hpxml::BoundaryType;
use hares_input::{PhysicsProfile, SimulationConfig};
use hares_types::{HaresError, ZoneId};
use std::collections::{HashMap, HashSet};

use crate::resolved::{
    InteriorConvectionModel, InteriorLongwaveModel, ResolvedPhysics, ResolvedPhysicsProfile,
    WindowInteriorConvectionModel,
};

/// The resolved assembly plan: one closed choice mapping a requested profile
/// and experimental interior-LWR method to explicit solver-wiring decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PhysicsPlan {
    Accurate,
    Fast,
    ExperimentalScriptF,
}

/// One expected Accurate interior-convection surface, derived from the
/// eligible solver boundaries and wiring before metadata is populated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedConvectionSurface {
    pub label: String,
    pub surface_input_col: usize,
    pub zone_state_row: usize,
    pub zone_input_col: usize,
}

/// One expected Accurate dynamic window-convection surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedWindowSurface {
    pub label: String,
    pub surface_input_col: usize,
    pub zone_state_row: usize,
    pub zone_input_col: usize,
}

/// One expected Accurate radiation enclosure: the zone and its emitted
/// surface count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedRadiationEnclosure {
    pub zone_id: ZoneId,
    pub surface_len: usize,
}

/// The wiring facts the plan validator compares against the built metadata.
/// `non_window_input_count` is the input dimension without any dedicated
/// window glass-node columns, the Fast layout's exact contract.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct PhysicsWiringExpectations {
    pub convection: Vec<ExpectedConvectionSurface>,
    pub windows: Vec<ExpectedWindowSurface>,
    pub enclosures: Vec<ExpectedRadiationEnclosure>,
    /// Expected radiation columns in flat enclosure order. Checking the
    /// sequence, not just its length, catches surfaces wired to another face.
    pub radiation_surface_input_cols: Vec<usize>,
    pub non_window_input_count: usize,
}

/// A fail-closed wiring defect, rendered as a typed construction error that
/// names the profile and the broken wiring contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PhysicsWiringDefect {
    pub profile: ResolvedPhysicsProfile,
    pub detail: String,
}

impl PhysicsWiringDefect {
    fn new(profile: ResolvedPhysicsProfile, detail: impl Into<String>) -> Self {
        Self {
            profile,
            detail: detail.into(),
        }
    }

    fn into_hares_error(self) -> HaresError {
        HaresError::Dwelling(format!(
            "physics profile '{}' wiring validation failed: {}",
            self.profile.as_str(),
            self.detail
        ))
    }
}

impl PhysicsPlan {
    /// Resolve the single assembly plan from the requested profile and the
    /// experimental interior-LWR method. The explicit experimental ScriptF
    /// construction carries the readback-only experimental identity rather
    /// than claiming Accurate or Fast.
    pub(super) fn for_assembly(
        sim_config: &SimulationConfig,
        interior_lwr_method: InteriorLwrMethod,
    ) -> Self {
        match interior_lwr_method {
            InteriorLwrMethod::ScriptF => Self::ExperimentalScriptF,
            InteriorLwrMethod::StarMesh => match sim_config.physics_profile {
                PhysicsProfile::Accurate => Self::Accurate,
                PhysicsProfile::Fast => Self::Fast,
            },
        }
    }

    /// The profile token this plan reports in the resolved read-back.
    pub(super) fn resolved_profile(self) -> ResolvedPhysicsProfile {
        match self {
            Self::Accurate => ResolvedPhysicsProfile::Accurate,
            Self::Fast => ResolvedPhysicsProfile::Fast,
            Self::ExperimentalScriptF => ResolvedPhysicsProfile::ExperimentalScriptF,
        }
    }

    /// Select the primary floating-surface Schur targets for this plan,
    /// evaluating only the selected target set's constructor.
    pub(super) fn schur_target_indices(
        self,
        exact: impl FnOnce() -> Vec<usize>,
        slabs: impl FnOnce() -> Vec<usize>,
    ) -> Vec<usize> {
        match self {
            Self::Accurate => exact(),
            Self::Fast => slabs(),
            Self::ExperimentalScriptF => Vec::new(),
        }
    }

    /// Select the outer (adjacent indoor partition face) Schur targets. Fast
    /// explicitly passes `None`, matching the legacy simplified wiring.
    pub(super) fn outer_schur_target_indices(
        self,
        exact: impl FnOnce() -> Vec<usize>,
    ) -> Option<Vec<usize>> {
        match self {
            Self::Accurate => Some(exact()),
            Self::Fast | Self::ExperimentalScriptF => None,
        }
    }

    /// Whether this plan populates the exact interior-exchange metadata
    /// (`interior_convection_surfaces` and `interior_exchange`).
    pub(super) fn populates_exact_interior_exchange(self) -> bool {
        match self {
            Self::Accurate => true,
            Self::Fast | Self::ExperimentalScriptF => false,
        }
    }

    /// Whether this plan adds the dedicated window glass-node input columns
    /// and their Schur maps.
    pub(super) fn uses_window_glass_columns(self) -> bool {
        match self {
            Self::Accurate => true,
            Self::Fast | Self::ExperimentalScriptF => false,
        }
    }

    /// Whether a boundary type may enter the primary interior Schur surface
    /// map under this plan.
    pub(super) fn includes_primary_schur_surface(self, boundary_type: &BoundaryType) -> bool {
        match self {
            Self::Accurate => true,
            Self::Fast => matches!(boundary_type, BoundaryType::Slab),
            Self::ExperimentalScriptF => false,
        }
    }

    /// A fail-closed wiring error naming this plan's profile and the concrete
    /// wiring defect.
    pub(super) fn wiring_error(self, detail: impl Into<String>) -> HaresError {
        PhysicsWiringDefect::new(self.resolved_profile(), detail).into_hares_error()
    }

    /// Whether this plan populates outer Schur maps for adjacent indoor faces.
    pub(super) fn uses_outer_schur_surfaces(self) -> bool {
        match self {
            Self::Accurate => true,
            Self::Fast | Self::ExperimentalScriptF => false,
        }
    }

    /// Validate the built solver metadata against this plan and the
    /// independent eligibility expectations, failing closed on any mismatch.
    pub(super) fn validate(
        self,
        config: &ThermalSolverConfig,
        n_inputs: usize,
        expectations: &PhysicsWiringExpectations,
    ) -> Result<(), HaresError> {
        match self {
            Self::Accurate => validate_accurate(config, n_inputs, expectations),
            Self::Fast => validate_fast(config, n_inputs, expectations),
            Self::ExperimentalScriptF => Ok(()),
        }
    }

    /// Derive the effective read-back strictly from built solver metadata
    /// after validation: zero-eligible categories report their effective
    /// linear/frozen/static model, and the experimental ScriptF arm reports
    /// its own longwave identity with the effective convection/window fields.
    pub(super) fn resolved_physics(self, config: &ThermalSolverConfig) -> ResolvedPhysics {
        let entry_longwave = || {
            if config
                .interior_exchange
                .radiation_enclosures
                .iter()
                .any(|enclosure| enclosure.surface_len >= 2)
            {
                InteriorLongwaveModel::StarMeshExactT4
            } else {
                InteriorLongwaveModel::StarMeshLinearized293K
            }
        };
        let convection = || {
            if config.interior_convection_surfaces.is_empty() {
                InteriorConvectionModel::AshraeSimpleFrozen
            } else {
                InteriorConvectionModel::TarpPerStep
            }
        };
        let window = || {
            if config.interior_exchange.window_surfaces.is_empty() {
                WindowInteriorConvectionModel::StaticUFactorFilm
            } else {
                WindowInteriorConvectionModel::Iso15099
            }
        };
        match self {
            Self::ExperimentalScriptF => ResolvedPhysics {
                profile: ResolvedPhysicsProfile::ExperimentalScriptF,
                interior_longwave: InteriorLongwaveModel::ScriptFExperimental,
                interior_convection: convection(),
                window_interior_convection: window(),
            },
            Self::Accurate | Self::Fast => ResolvedPhysics {
                profile: self.resolved_profile(),
                interior_longwave: entry_longwave(),
                interior_convection: convection(),
                window_interior_convection: window(),
            },
        }
    }
}

fn validate_accurate(
    config: &ThermalSolverConfig,
    n_inputs: usize,
    expectations: &PhysicsWiringExpectations,
) -> Result<(), HaresError> {
    let profile = ResolvedPhysicsProfile::Accurate;
    if !config.interior_lwr_zones.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "StarMesh interior_lwr_zones metadata must be empty under Accurate, found {} zone(s)",
                config.interior_lwr_zones.len()
            ),
        )
        .into_hares_error());
    }
    if config.interior_convection_surfaces.len() != expectations.convection.len() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "interior convection wiring mismatch: expected {} eligible face(s) {:?}, built {}",
                expectations.convection.len(),
                expectations
                    .convection
                    .iter()
                    .map(|surface| surface.label.as_str())
                    .collect::<Vec<_>>(),
                config.interior_convection_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    let built_convection: HashSet<(usize, usize, usize)> = config
        .interior_convection_surfaces
        .iter()
        .map(|surface| {
            (
                surface.surface_input_col,
                surface.zone_state_row,
                surface.zone_input_col,
            )
        })
        .collect();
    for expected in &expectations.convection {
        let key = (
            expected.surface_input_col,
            expected.zone_state_row,
            expected.zone_input_col,
        );
        if !built_convection.contains(&key) {
            return Err(PhysicsWiringDefect::new(
                profile,
                format!(
                    "interior convection surface {}: missing expected metadata/column wiring \
                     (surface column {}, zone state row {}, zone input column {})",
                    expected.label,
                    expected.surface_input_col,
                    expected.zone_state_row,
                    expected.zone_input_col
                ),
            )
            .into_hares_error());
        }
    }
    let window_columns = expectations.windows.len();
    if config.interior_exchange.window_surfaces.len() != expectations.windows.len() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "window interior convection wiring mismatch: expected {} eligible window(s) {:?}, built {}",
                expectations.windows.len(),
                expectations
                    .windows
                    .iter()
                    .map(|window| window.label.as_str())
                    .collect::<Vec<_>>(),
                config.interior_exchange.window_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    let built_windows: HashMap<
        (usize, usize, usize),
        &hares_envelope::WindowInteriorConvectionSurface,
    > = config
        .interior_exchange
        .window_surfaces
        .iter()
        .map(|window| {
            (
                (
                    window.surface_input_col,
                    window.zone_state_row,
                    window.zone_input_col,
                ),
                window,
            )
        })
        .collect();
    for expected in &expectations.windows {
        let key = (
            expected.surface_input_col,
            expected.zone_state_row,
            expected.zone_input_col,
        );
        let Some(window) = built_windows.get(&key).copied() else {
            return Err(PhysicsWiringDefect::new(
                profile,
                format!(
                    "window interior convection surface {}: missing expected metadata/column wiring \
                     (surface column {}, zone state row {}, zone input column {})",
                    expected.label,
                    expected.surface_input_col,
                    expected.zone_state_row,
                    expected.zone_input_col
                ),
            )
            .into_hares_error());
        };
        let Some(radiation) = config
            .interior_exchange
            .radiation_surfaces
            .get(window.radiation_surface_index)
        else {
            return Err(PhysicsWiringDefect::new(
                profile,
                format!(
                    "window interior convection surface {}: radiation surface index {} is missing",
                    expected.label, window.radiation_surface_index
                ),
            )
            .into_hares_error());
        };
        if radiation.input_col != expected.surface_input_col {
            return Err(PhysicsWiringDefect::new(
                profile,
                format!(
                    "window interior convection surface {}: radiation surface column {} differs \
                     from expected glass-node column {}",
                    expected.label, radiation.input_col, expected.surface_input_col
                ),
            )
            .into_hares_error());
        }
    }
    if config.interior_exchange.radiation_surfaces.len()
        != expectations.radiation_surface_input_cols.len()
    {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "interior radiation surface wiring mismatch: expected {} eligible surface(s), built {}",
                expectations.radiation_surface_input_cols.len(),
                config.interior_exchange.radiation_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    for (index, (expected_col, built)) in expectations
        .radiation_surface_input_cols
        .iter()
        .zip(&config.interior_exchange.radiation_surfaces)
        .enumerate()
    {
        if built.input_col != *expected_col {
            return Err(PhysicsWiringDefect::new(
                profile,
                format!(
                    "interior radiation surface {index}: input column {} differs from expected \
                     column {expected_col}",
                    built.input_col
                ),
            )
            .into_hares_error());
        }
    }
    let expected_enclosure_lengths: Vec<usize> = expectations
        .enclosures
        .iter()
        .map(|enclosure| enclosure.surface_len)
        .collect();
    let built_enclosure_lengths: Vec<usize> = config
        .interior_exchange
        .radiation_enclosures
        .iter()
        .map(|enclosure| enclosure.surface_len)
        .collect();
    if built_enclosure_lengths != expected_enclosure_lengths {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "interior radiation enclosure wiring mismatch: expected enclosure lengths \
                 {expected_enclosure_lengths:?} for zones {:?}, built {built_enclosure_lengths:?}",
                expectations
                    .enclosures
                    .iter()
                    .map(|enclosure| enclosure.zone_id)
                    .collect::<Vec<_>>()
            ),
        )
        .into_hares_error());
    }
    let expected_inputs = expectations
        .non_window_input_count
        .saturating_add(window_columns);
    if n_inputs != expected_inputs {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "interior-exchange input column wiring mismatch: built {n_inputs} input column(s), \
                 expected {expected_inputs} ({} non-window + {window_columns} window glass-node)",
                expectations.non_window_input_count
            ),
        )
        .into_hares_error());
    }
    Ok(())
}

fn validate_fast(
    config: &ThermalSolverConfig,
    n_inputs: usize,
    expectations: &PhysicsWiringExpectations,
) -> Result<(), HaresError> {
    let profile = ResolvedPhysicsProfile::Fast;
    if !config.interior_convection_surfaces.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected interior_convection_surfaces exact metadata: {} surface(s)",
                config.interior_convection_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    if !config.interior_exchange.radiation_surfaces.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected interior exchange radiation_surfaces metadata: {} surface(s)",
                config.interior_exchange.radiation_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    if !config.interior_exchange.radiation_enclosures.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected interior exchange radiation_enclosures metadata: {} enclosure(s)",
                config.interior_exchange.radiation_enclosures.len()
            ),
        )
        .into_hares_error());
    }
    if !config.interior_exchange.window_surfaces.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected interior exchange window_surfaces metadata: {} window(s)",
                config.interior_exchange.window_surfaces.len()
            ),
        )
        .into_hares_error());
    }
    if !config.interior_lwr_zones.is_empty() {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected StarMesh interior_lwr_zones metadata: {} zone(s)",
                config.interior_lwr_zones.len()
            ),
        )
        .into_hares_error());
    }
    if n_inputs != expectations.non_window_input_count {
        return Err(PhysicsWiringDefect::new(
            profile,
            format!(
                "unexpected window glass-node input columns: built {n_inputs} input column(s), \
                 expected {} without dedicated window glass-node columns",
                expectations.non_window_input_count
            ),
        )
        .into_hares_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_envelope::{
        InteriorConvectionSurface, InteriorExchangeConfig, InteriorLwrZoneConfig,
        InteriorRadiationEnclosure, InteriorRadiationSurface, WindowInteriorConvectionSurface,
    };

    fn config_with(profile: PhysicsProfile) -> SimulationConfig {
        let mut config = SimulationConfig::from_toml(
            "start_time = \"2026-01-01T12:00:00Z\"\n\
             duration = 3600\n\
             time_res = 60\n\
             warmup = \"disabled\"\n",
        )
        .expect("minimal simulation config parses");
        config.physics_profile = profile;
        config
    }

    fn convection_surface(
        input_col: usize,
        zone_row: usize,
        zone_col: usize,
    ) -> InteriorConvectionSurface {
        InteriorConvectionSurface {
            surface_input_col: input_col,
            zone_state_row: zone_row,
            zone_input_col: zone_col,
            diagnostic_index: None,
            area_m2: 10.0,
            tilt_deg: 90.0,
            h_static_w_m2_k: 3.0,
            r_th_k_w: 0.01,
            temp_from_state: Vec::new(),
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }
    }

    fn radiation_surface(input_col: usize) -> InteriorRadiationSurface {
        InteriorRadiationSurface {
            input_col,
            area_m2: 10.0,
            emissivity: 0.9,
            r_th_k_w: 0.01,
            temp_from_state: Vec::new(),
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }
    }

    fn window_surface(
        input_col: usize,
        zone_row: usize,
        zone_col: usize,
    ) -> WindowInteriorConvectionSurface {
        WindowInteriorConvectionSurface {
            zone_id: ZoneId(1),
            zone_state_row: zone_row,
            zone_input_col: zone_col,
            surface_input_col: input_col,
            radiation_surface_index: 0,
            diagnostic_index: None,
            area_m2: 3.0,
            tilt_deg: 90.0,
            height_m: 1.2192,
            h_static_w_m2_k: 3.0,
        }
    }

    fn base_expectations() -> PhysicsWiringExpectations {
        PhysicsWiringExpectations {
            non_window_input_count: 5,
            ..PhysicsWiringExpectations::default()
        }
    }

    #[test]
    fn plan_maps_profiles_and_experimental_method_to_explicit_wiring() {
        let accurate = PhysicsPlan::for_assembly(
            &config_with(PhysicsProfile::Accurate),
            InteriorLwrMethod::StarMesh,
        );
        let fast = PhysicsPlan::for_assembly(
            &config_with(PhysicsProfile::Fast),
            InteriorLwrMethod::StarMesh,
        );
        let scriptf = PhysicsPlan::for_assembly(
            &config_with(PhysicsProfile::Accurate),
            InteriorLwrMethod::ScriptF,
        );
        assert_eq!(
            accurate.resolved_profile(),
            ResolvedPhysicsProfile::Accurate
        );
        assert_eq!(fast.resolved_profile(), ResolvedPhysicsProfile::Fast);
        assert_eq!(
            scriptf.resolved_profile(),
            ResolvedPhysicsProfile::ExperimentalScriptF
        );

        assert_eq!(
            accurate.schur_target_indices(
                || vec![1, 2],
                || { panic!("Accurate must not construct Fast slab targets") }
            ),
            vec![1, 2]
        );
        assert_eq!(
            fast.schur_target_indices(
                || panic!("Fast must not construct exact targets"),
                || vec![2]
            ),
            vec![2]
        );
        assert!(
            scriptf
                .schur_target_indices(
                    || panic!("ScriptF must not construct exact targets"),
                    || panic!("ScriptF must not construct Fast slab targets")
                )
                .is_empty()
        );
        assert_eq!(
            accurate.outer_schur_target_indices(|| vec![3]),
            Some(vec![3])
        );
        assert_eq!(
            fast.outer_schur_target_indices(|| panic!("Fast must not construct outer maps")),
            None
        );
        assert_eq!(
            scriptf.outer_schur_target_indices(|| panic!("ScriptF must not construct outer maps")),
            None
        );

        assert!(accurate.populates_exact_interior_exchange());
        assert!(!fast.populates_exact_interior_exchange());
        assert!(!scriptf.populates_exact_interior_exchange());
        assert!(accurate.uses_window_glass_columns());
        assert!(!fast.uses_window_glass_columns());
        assert!(!scriptf.uses_window_glass_columns());

        assert!(accurate.includes_primary_schur_surface(&BoundaryType::Wall));
        assert!(!fast.includes_primary_schur_surface(&BoundaryType::Wall));
        assert!(fast.includes_primary_schur_surface(&BoundaryType::Slab));
        assert!(!scriptf.includes_primary_schur_surface(&BoundaryType::Slab));
    }

    #[test]
    fn accurate_validation_rejects_missing_convection_window_and_enclosure_metadata() {
        let plan = PhysicsPlan::Accurate;
        let config = ThermalSolverConfig::new(ZoneId(1));

        let mut expectations = base_expectations();
        expectations.convection.push(ExpectedConvectionSurface {
            label: "surface 3 ('wall') interior face".to_string(),
            surface_input_col: 2,
            zone_state_row: 0,
            zone_input_col: 4,
        });
        let err = plan
            .validate(&config, 5, &expectations)
            .expect_err("missing convection metadata must fail closed");
        let message = err.to_string();
        assert!(message.contains("'accurate'"), "{message}");
        assert!(message.contains("wiring validation failed"), "{message}");
        assert!(message.contains("surface 3"), "{message}");

        let mut expectations = base_expectations();
        expectations.windows.push(ExpectedWindowSurface {
            label: "surface 4 ('window')".to_string(),
            surface_input_col: 2,
            zone_state_row: 0,
            zone_input_col: 4,
        });
        expectations.radiation_surface_input_cols = vec![2];
        expectations.enclosures.push(ExpectedRadiationEnclosure {
            zone_id: ZoneId(1),
            surface_len: 1,
        });
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.interior_exchange = InteriorExchangeConfig {
            radiation_surfaces: vec![radiation_surface(2)],
            radiation_enclosures: vec![InteriorRadiationEnclosure {
                surface_start: 0,
                surface_len: 1,
            }],
            window_surfaces: Vec::new(),
        };
        let err = plan
            .validate(&config, 6, &expectations)
            .expect_err("missing window metadata must fail closed");
        let message = err.to_string();
        assert!(message.contains("'accurate'"), "{message}");
        assert!(message.contains("window interior convection"), "{message}");
        assert!(message.contains("surface 4"), "{message}");

        let mut expectations = base_expectations();
        expectations.radiation_surface_input_cols = vec![1, 2];
        expectations.enclosures.push(ExpectedRadiationEnclosure {
            zone_id: ZoneId(1),
            surface_len: 2,
        });
        let config = ThermalSolverConfig::new(ZoneId(1));
        let err = plan
            .validate(&config, 5, &expectations)
            .expect_err("missing radiation enclosure must fail closed");
        let message = err.to_string();
        assert!(message.contains("'accurate'"), "{message}");
        assert!(message.contains("radiation"), "{message}");
    }

    #[test]
    fn accurate_validation_rejects_miswired_radiation_columns() {
        let plan = PhysicsPlan::Accurate;
        let mut expectations = base_expectations();
        expectations.radiation_surface_input_cols = vec![1, 2];
        expectations.enclosures.push(ExpectedRadiationEnclosure {
            zone_id: ZoneId(1),
            surface_len: 2,
        });
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.interior_exchange = InteriorExchangeConfig {
            radiation_surfaces: vec![radiation_surface(2), radiation_surface(1)],
            radiation_enclosures: vec![InteriorRadiationEnclosure {
                surface_start: 0,
                surface_len: 2,
            }],
            window_surfaces: Vec::new(),
        };

        let err = plan
            .validate(&config, 5, &expectations)
            .expect_err("radiation columns assigned to the wrong face must fail closed");
        let message = err.to_string();
        assert!(message.contains("'accurate'"), "{message}");
        assert!(message.contains("radiation surface"), "{message}");
        assert!(message.contains("column"), "{message}");
    }

    #[test]
    fn accurate_validation_accepts_matching_metadata_and_reads_effective_models() {
        let plan = PhysicsPlan::Accurate;
        let mut expectations = base_expectations();
        expectations.convection.push(ExpectedConvectionSurface {
            label: "surface 0 ('wall') interior face".to_string(),
            surface_input_col: 2,
            zone_state_row: 0,
            zone_input_col: 4,
        });
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.interior_convection_surfaces = vec![convection_surface(2, 0, 4)];
        plan.validate(&config, 5, &expectations)
            .expect("matching metadata validates");

        let physics = plan.resolved_physics(&config);
        assert_eq!(physics.profile, ResolvedPhysicsProfile::Accurate);
        assert_eq!(
            physics.interior_convection,
            InteriorConvectionModel::TarpPerStep
        );
        assert_eq!(
            physics.interior_longwave,
            InteriorLongwaveModel::StarMeshLinearized293K,
            "a single-face or absent enclosure reports the effective linearized longwave"
        );
        assert_eq!(
            physics.window_interior_convection,
            WindowInteriorConvectionModel::StaticUFactorFilm
        );

        config.interior_exchange = InteriorExchangeConfig {
            radiation_surfaces: vec![radiation_surface(1), radiation_surface(2)],
            radiation_enclosures: vec![InteriorRadiationEnclosure {
                surface_start: 0,
                surface_len: 2,
            }],
            window_surfaces: Vec::new(),
        };
        let physics = plan.resolved_physics(&config);
        assert_eq!(
            physics.interior_longwave,
            InteriorLongwaveModel::StarMeshExactT4
        );
    }

    #[test]
    fn experimental_scriptf_readback_reports_truthful_experimental_identity() {
        let plan = PhysicsPlan::for_assembly(
            &config_with(PhysicsProfile::Fast),
            InteriorLwrMethod::ScriptF,
        );
        let config = ThermalSolverConfig::new(ZoneId(1));
        let physics = plan.resolved_physics(&config);
        assert_eq!(physics.profile, ResolvedPhysicsProfile::ExperimentalScriptF);
        assert_eq!(
            physics.interior_longwave,
            InteriorLongwaveModel::ScriptFExperimental
        );
        assert_eq!(
            physics.interior_convection,
            InteriorConvectionModel::AshraeSimpleFrozen
        );
        assert_eq!(
            physics.window_interior_convection,
            WindowInteriorConvectionModel::StaticUFactorFilm
        );
    }

    #[test]
    fn fast_validation_rejects_every_exact_metadata_surface_and_window_columns() {
        let plan = PhysicsPlan::Fast;
        let expectations = base_expectations();
        let base = ThermalSolverConfig::new(ZoneId(1));
        plan.validate(&base, 5, &expectations)
            .expect("empty Fast metadata validates");

        let cases: Vec<(&str, ThermalSolverConfig)> = vec![
            (
                "interior_convection_surfaces",
                ThermalSolverConfig {
                    interior_convection_surfaces: vec![convection_surface(2, 0, 4)],
                    ..ThermalSolverConfig::new(ZoneId(1))
                },
            ),
            (
                "radiation_surfaces",
                ThermalSolverConfig {
                    interior_exchange: InteriorExchangeConfig {
                        radiation_surfaces: vec![radiation_surface(2)],
                        ..InteriorExchangeConfig::default()
                    },
                    ..ThermalSolverConfig::new(ZoneId(1))
                },
            ),
            (
                "radiation_enclosures",
                ThermalSolverConfig {
                    interior_exchange: InteriorExchangeConfig {
                        radiation_enclosures: vec![InteriorRadiationEnclosure {
                            surface_start: 0,
                            surface_len: 2,
                        }],
                        ..InteriorExchangeConfig::default()
                    },
                    ..ThermalSolverConfig::new(ZoneId(1))
                },
            ),
            (
                "window_surfaces",
                ThermalSolverConfig {
                    interior_exchange: InteriorExchangeConfig {
                        window_surfaces: vec![window_surface(2, 0, 4)],
                        ..InteriorExchangeConfig::default()
                    },
                    ..ThermalSolverConfig::new(ZoneId(1))
                },
            ),
            (
                "interior_lwr_zones",
                ThermalSolverConfig {
                    interior_lwr_zones: vec![InteriorLwrZoneConfig {
                        zone_id: ZoneId(1),
                        surfaces: Vec::new(),
                        scriptf: None,
                    }],
                    ..ThermalSolverConfig::new(ZoneId(1))
                },
            ),
        ];
        for (label, config) in cases {
            let err = plan
                .validate(&config, 5, &expectations)
                .expect_err("Fast must reject exact metadata");
            let message = err.to_string();
            assert!(message.contains("'fast'"), "{label}: {message}");
            assert!(
                message.contains("wiring validation failed"),
                "{label}: {message}"
            );
            assert!(
                message.contains(label),
                "{label}: message must name the offending metadata: {message}"
            );
        }

        let err = plan
            .validate(&base, 7, &expectations)
            .expect_err("Fast must reject extra window glass-node input columns");
        let message = err.to_string();
        assert!(message.contains("'fast'"), "{message}");
        assert!(
            message.contains("window glass-node input columns"),
            "{message}"
        );
    }

    #[test]
    fn zero_eligible_plan_readback_is_profile_accurate_with_effective_fallbacks() {
        let plan = PhysicsPlan::Accurate;
        let config = ThermalSolverConfig::new(ZoneId(1));
        let physics = plan.resolved_physics(&config);
        assert_eq!(physics.profile, ResolvedPhysicsProfile::Accurate);
        assert_eq!(
            physics.interior_longwave,
            InteriorLongwaveModel::StarMeshLinearized293K
        );
        assert_eq!(
            physics.interior_convection,
            InteriorConvectionModel::AshraeSimpleFrozen
        );
        assert_eq!(
            physics.window_interior_convection,
            WindowInteriorConvectionModel::StaticUFactorFilm
        );
    }
}
