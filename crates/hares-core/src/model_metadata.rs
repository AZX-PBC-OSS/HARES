//! The run's versioned model metadata: the `capability_flags` and
//! `model_validity` every `RunResult` carries.
//!
//! Both records are derived from the run's live resolved model and
//! equipment roster at finalisation, not from build constants: a flag is
//! active only when the run's configuration actually takes the corrected
//! model path. Downstream analytics read them to know which physics and
//! control corrections are active in a run without reading release notes.

use serde::Serialize;

use hares_envelope::boundary_rc::{RCPath, resolves_to_band_limited_ladder, split_rc_layer_count};
use hares_equipment::Equipment;
use hares_input::hpxml::BoundaryType;

use crate::resolved::{RValueSource, ResolvedModel};

/// Version of the `capability_flags` / `model_validity` metadata contract.
///
/// Self-contained: it versions only these two result records and is
/// independent of the checkpoint, thermal-snapshot, envelope and crate
/// versions.
pub const MODEL_METADATA_VERSION: u32 = 1;

/// One model correction the engine applies, in the canonical order
/// [`ModelCorrection::ALL`] lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCorrection {
    /// A slab boundary resolved through a corrected ground-coupling model:
    /// the 2D Kiva ground domain (`RValueSource::KivaSlab`) on the live
    /// HPXML path, or the ISO 13370 reduced annual-harmonic zone-to-ground
    /// model (`RValueSource::SlabIso13370`) on the retained legacy and
    /// analytical path. Together they replace the flat F-factor path.
    ///
    /// Selected by: the run's building has at least one `Slab` boundary
    /// resolving through either corrected ground path. Without a slab
    /// boundary the correction is `NotApplicable`.
    GroundCouplingIso13370Slab,
    /// A below-grade foundation wall resolved through a corrected
    /// ground-coupling model: the 2D Kiva ground domain
    /// (`RValueSource::KivaFoundationWall`) on the live HPXML path, or the
    /// ISO 13370 steady-state and whole-basement periodic ground model
    /// (`RValueSource::FoundationWallIso13370`) on the retained legacy and
    /// analytical path.
    ///
    /// Selected by: a `FoundationWall` boundary resolving through either
    /// corrected ground path. A run with a foundation wall that resolves
    /// through another resistance path (an above-grade strip, an explicit
    /// material stack or the LUT/fallback path) and no corrected ground wall
    /// reports `Inactive`.
    GroundCouplingIso13370FoundationWall,
    /// A boundary layer resolved into more than one diurnal RC sub-layer
    /// (`split_rc_layer_count > 1`): the corrected diffusion-length split
    /// rule that applies to every two-faced material layer and every kept
    /// same-zone fin layer, whether material or precomputed.
    ///
    /// Selected by: a resolved layer on one of those paths whose areal
    /// `(r, c)` exceeds one diurnal sub-layer. Two-faced precomputed LUT
    /// layers retain their supplied discretization. A run with capacitive
    /// layers that all resolve to one node reports `Inactive`; a run with
    /// no capacitive layer (legacy ISO ground boundaries, the fallback
    /// single resistor, fenestration) reports `NotApplicable`.
    EnvelopeRcSplit,
    /// A two-faced material boundary layer resolved past the five-sub-node
    /// cap and condensed to the fitted five-node band-limited ladder
    /// (`resolves_to_band_limited_ladder`), the envelope's corrected
    /// resolution reduction. Same-zone fins and two-faced precomputed LUT
    /// layers never take the reduction.
    ///
    /// Selected by: a non-same-zone capacitive material layer whose diurnal
    /// sub-layer count exceeds the cap. A run whose two-faced layers all
    /// stay at or below the cap, or take the precomputed path, reports
    /// `Inactive`; a run with no such layer reports `NotApplicable`.
    EnvelopeBandLimitedLadder,
    /// At least one space-conditioning HVAC unit runs the solver-driven
    /// load-to-setpoint part-load control law
    /// (`Equipment::hvac_load_to_setpoint`), the correction that retired the
    /// sub-300 s cycling controller.
    ///
    /// Selected by: the roster's equipment configuration. Every real HVAC
    /// class runs the law at every resolution; the generic `Ideal HVAC` unit
    /// runs it when its active `ideal_capacity_mode` is `on`, or `auto` at a
    /// step of at least 300 s or with four or more speeds; sequential
    /// allocation forces it; the generic `Other` placeholder only opts in
    /// through its thermostat flag; and custom heating/cooling equipment
    /// declares the law through `Equipment::hvac_load_to_setpoint` (the
    /// trait default reports `Some(false)` for a heating or cooling end use
    /// without sampling per-step solver targets). A run with a
    /// space-conditioning HVAC unit that takes another part-load path and
    /// none that runs load-to-setpoint reports `Inactive`; a run with no space-conditioning
    /// HVAC unit reports `NotApplicable`.
    HvacLoadToSetpoint,
}

impl ModelCorrection {
    /// Every correction the metadata reports, in deterministic canonical
    /// order (the order [`ModelValidity::corrections`] and the Python
    /// read-back list carry).
    pub const ALL: [Self; 5] = [
        Self::GroundCouplingIso13370Slab,
        Self::GroundCouplingIso13370FoundationWall,
        Self::EnvelopeRcSplit,
        Self::EnvelopeBandLimitedLadder,
        Self::HvacLoadToSetpoint,
    ];

    /// The correction's stable machine-readable name (the serde
    /// serialisation and the Python read-back string).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GroundCouplingIso13370Slab => "ground_coupling_iso13370_slab",
            Self::GroundCouplingIso13370FoundationWall => {
                "ground_coupling_iso13370_foundation_wall"
            }
            Self::EnvelopeRcSplit => "envelope_rc_split",
            Self::EnvelopeBandLimitedLadder => "envelope_band_limited_ladder",
            Self::HvacLoadToSetpoint => "hvac_load_to_setpoint",
        }
    }
}

/// The model corrections active in one run, each flag derived from the run's
/// resolved model configuration and ordered as named fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapabilityFlags {
    /// Contract version (`MODEL_METADATA_VERSION`).
    pub version: u32,
    /// True when a slab boundary resolved through a corrected ground-coupling
    /// model: the 2D Kiva ground domain on the live HPXML path or the
    /// retained ISO 13370 reduced annual-harmonic path. See
    /// [`ModelCorrection::GroundCouplingIso13370Slab`].
    pub ground_coupling_iso13370_slab: bool,
    /// True when a below-grade foundation wall resolved through a corrected
    /// ground-coupling model: the 2D Kiva ground domain on the live HPXML
    /// path or the retained ISO 13370 steady-state and whole-basement
    /// periodic path. See
    /// [`ModelCorrection::GroundCouplingIso13370FoundationWall`].
    pub ground_coupling_iso13370_foundation_wall: bool,
    /// True when at least one resolved boundary layer splits into multiple
    /// diurnal RC sub-layers. See [`ModelCorrection::EnvelopeRcSplit`].
    pub envelope_rc_split: bool,
    /// True when at least one two-faced material boundary layer exceeds the
    /// five-sub-node cap and condenses to the band-limited ladder. See
    /// [`ModelCorrection::EnvelopeBandLimitedLadder`].
    pub envelope_band_limited_ladder: bool,
    /// True when at least one space-conditioning HVAC unit runs the
    /// solver-driven load-to-setpoint part-load control law. See
    /// [`ModelCorrection::HvacLoadToSetpoint`].
    pub hvac_load_to_setpoint: bool,
}

/// How one model correction applies to a run's configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCorrectionState {
    /// The run's configuration takes the corrected model path for this
    /// correction.
    Active,
    /// The correction's model surface is present in this run, but the
    /// configuration does not exercise the corrected path.
    Inactive,
    /// This run has no model surface the correction covers.
    NotApplicable,
}

impl ModelCorrectionState {
    /// The state's stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::NotApplicable => "not_applicable",
        }
    }
}

/// One correction's applicability to a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelCorrectionValidity {
    /// Which correction this entry reports.
    pub correction: ModelCorrection,
    /// How the correction applies to this run's configuration.
    pub state: ModelCorrectionState,
}

/// The scope of a run's model validity: whether every correction that
/// applies to the run's configured model is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelValidityScope {
    /// Every model correction that applies to this run is active.
    Full,
    /// At least one correction that applies to this run is inactive.
    Partial,
    /// No model correction applies to this run.
    NotApplicable,
}

impl ModelValidityScope {
    /// The scope's stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial => "partial",
            Self::NotApplicable => "not_applicable",
        }
    }
}

/// The run's model validity: each engine correction's applicability to the
/// run's configuration, in deterministic canonical order, and the overall
/// scope of the corrected model the run covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelValidity {
    /// Contract version (`MODEL_METADATA_VERSION`).
    pub version: u32,
    /// The scope of the run's model validity.
    pub scope: ModelValidityScope,
    /// One entry per model correction, in [`ModelCorrection::ALL`] order.
    pub corrections: Vec<ModelCorrectionValidity>,
}

/// Derives a run's capability flags and model validity from its live
/// resolved model and equipment roster.
pub(crate) fn derive_model_metadata(
    resolved: &ResolvedModel,
    equipment: &[Box<dyn Equipment>],
) -> (CapabilityFlags, ModelValidity) {
    let slab_state = if resolved.boundaries.iter().any(|boundary| {
        matches!(
            boundary.r_source,
            RValueSource::SlabIso13370 | RValueSource::KivaSlab
        )
    }) {
        ModelCorrectionState::Active
    } else if resolved
        .boundaries
        .iter()
        .any(|boundary| boundary.kind == BoundaryType::Slab)
    {
        ModelCorrectionState::Inactive
    } else {
        ModelCorrectionState::NotApplicable
    };

    let foundation_wall_state = if resolved.boundaries.iter().any(|boundary| {
        matches!(
            boundary.r_source,
            RValueSource::FoundationWallIso13370 | RValueSource::KivaFoundationWall
        )
    }) {
        ModelCorrectionState::Active
    } else if resolved
        .boundaries
        .iter()
        .any(|boundary| boundary.kind == BoundaryType::FoundationWall)
    {
        ModelCorrectionState::Inactive
    } else {
        ModelCorrectionState::NotApplicable
    };

    let mut has_capacitive_layer = false;
    let mut rc_split_active = false;
    let mut has_two_faced_capacitive_layer = false;
    let mut ladder_active = false;
    for boundary in &resolved.boundaries {
        for layer in &boundary.layers {
            let r = layer.r_m2k_w;
            let c = layer.c_j_m2k;
            if !(r.is_finite() && c.is_finite() && r > 0.0 && c > 0.0) {
                continue;
            }
            has_capacitive_layer = true;
            let takes_diurnal_split = match boundary.rc_path {
                RCPath::MaterialLayer => true,
                RCPath::Precomputed => boundary.same_zone,
                RCPath::FallbackR => false,
            };
            if takes_diurnal_split && split_rc_layer_count(r, c) > 1 {
                rc_split_active = true;
            }
            if !boundary.same_zone {
                has_two_faced_capacitive_layer = true;
                if boundary.rc_path == RCPath::MaterialLayer
                    && resolves_to_band_limited_ladder(r, c)
                {
                    ladder_active = true;
                }
            }
        }
    }
    let rc_split_state = if rc_split_active {
        ModelCorrectionState::Active
    } else if has_capacitive_layer {
        ModelCorrectionState::Inactive
    } else {
        ModelCorrectionState::NotApplicable
    };
    let ladder_state = if ladder_active {
        ModelCorrectionState::Active
    } else if has_two_faced_capacitive_layer {
        ModelCorrectionState::Inactive
    } else {
        ModelCorrectionState::NotApplicable
    };

    let time_res_s = i64::from(resolved.clock.time_res_s);
    let mut hvac_present = false;
    let mut hvac_active = false;
    for eq in equipment {
        match eq.hvac_load_to_setpoint(time_res_s) {
            Some(true) => {
                hvac_present = true;
                hvac_active = true;
            }
            Some(false) => hvac_present = true,
            None => {}
        }
    }
    let hvac_state = if hvac_active {
        ModelCorrectionState::Active
    } else if hvac_present {
        ModelCorrectionState::Inactive
    } else {
        ModelCorrectionState::NotApplicable
    };

    let state_of = |correction: ModelCorrection| match correction {
        ModelCorrection::GroundCouplingIso13370Slab => slab_state,
        ModelCorrection::GroundCouplingIso13370FoundationWall => foundation_wall_state,
        ModelCorrection::EnvelopeRcSplit => rc_split_state,
        ModelCorrection::EnvelopeBandLimitedLadder => ladder_state,
        ModelCorrection::HvacLoadToSetpoint => hvac_state,
    };
    let corrections: Vec<ModelCorrectionValidity> = ModelCorrection::ALL
        .into_iter()
        .map(|correction| ModelCorrectionValidity {
            correction,
            state: state_of(correction),
        })
        .collect();
    let any_applicable = corrections
        .iter()
        .any(|entry| entry.state != ModelCorrectionState::NotApplicable);
    let any_inactive = corrections
        .iter()
        .any(|entry| entry.state == ModelCorrectionState::Inactive);
    let scope = if !any_applicable {
        ModelValidityScope::NotApplicable
    } else if any_inactive {
        ModelValidityScope::Partial
    } else {
        ModelValidityScope::Full
    };

    let capability_flags = CapabilityFlags {
        version: MODEL_METADATA_VERSION,
        ground_coupling_iso13370_slab: slab_state == ModelCorrectionState::Active,
        ground_coupling_iso13370_foundation_wall: foundation_wall_state
            == ModelCorrectionState::Active,
        envelope_rc_split: rc_split_state == ModelCorrectionState::Active,
        envelope_band_limited_ladder: ladder_state == ModelCorrectionState::Active,
        hvac_load_to_setpoint: hvac_state == ModelCorrectionState::Active,
    };
    let model_validity = ModelValidity {
        version: MODEL_METADATA_VERSION,
        scope,
        corrections,
    };
    (capability_flags, model_validity)
}
