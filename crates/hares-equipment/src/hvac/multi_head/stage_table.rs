//! Read-only resolved stage/curve summary for a multi-head mini-split config.

use hares_types::ZoneKey;
use serde::{Deserialize, Serialize};

use crate::hvac::speed_control::SpeedControlMode;

use super::config::{
    HeadConfig, MultiHeadMiniSplitConfig, OutdoorPerformanceModel, VrfSysCurveAxisConfig,
};

/// Which outdoor performance model an axis summary came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultiHeadOutdoorModelKind {
    /// Explicit EnergyPlus VRF system curves.
    VrfSysCurve,
    /// Continuous residential multi-speed stage table.
    MultispeedStages,
}

/// Curve coefficients carried by a VRF axis summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiHeadVrfCurveSummary {
    /// Low/default capacity temperature-modifier biquadratic.
    pub cap_ft: [f64; 6],
    /// Low/default EIR temperature-modifier biquadratic.
    pub eir_ft: [f64; 6],
    /// Optional high-outdoor-temperature capacity curve.
    pub cap_ft_high: Option<[f64; 6]>,
    /// Optional high-outdoor-temperature EIR curve.
    pub eir_ft_high: Option<[f64; 6]>,
    /// Outdoor boundary temperature separating low/high curves `[C]`.
    pub outdoor_temp_boundary_c: Option<f64>,
    /// Cubic EIR-FPLR curve below PLR 1.0.
    pub eir_fplr_low: [f64; 4],
    /// Optional cubic EIR-FPLR curve above PLR 1.0.
    pub eir_fplr_high: Option<[f64; 4]>,
    /// Cycling PLF curve.
    pub plf_fplr: [f64; 3],
    /// Minimum part-load ratio.
    pub min_plr: f64,
}

/// One outdoor axis summary in the [`MultiHeadStageTable`].
///
/// When the input layer deferred this axis to autosizing (pre-build
/// inspection), `rated_capacity_w` is `0.0`, `rated_eir` is `None`, and
/// `stage_capacities_w` is empty while `capacity_ratios` carries the resolved
/// ratio ladder; `autosize` is `true`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiHeadOutdoorAxisSummary {
    /// Which outdoor model produced the summary.
    pub model: MultiHeadOutdoorModelKind,
    /// Rated capacity `[W]` (`0.0` while the axis is pending autosize).
    pub rated_capacity_w: f64,
    /// Rated EIR `[W/W]` for a VRF curve axis (`None` while pending).
    pub rated_eir: Option<f64>,
    /// Stage capacities `[W]` (one entry for a VRF curve axis; empty while the
    /// axis is pending autosize).
    pub stage_capacities_w: Vec<f64>,
    /// Stage capacities relative to the top stage.
    pub capacity_ratios: Vec<f64>,
    /// Stage energy input ratios `[W/W]`.
    pub stage_eirs: Vec<f64>,
    /// Speed-control mode for a multi-speed axis.
    pub speed_control_mode: Option<SpeedControlMode>,
    /// VRF curve summary when the axis uses `VrfSysCurve`.
    pub curve_summary: Option<MultiHeadVrfCurveSummary>,
    /// Whether the input layer autosized any head or outdoor capacity on this axis.
    pub autosize: bool,
}

/// One ordered indoor-head summary in the [`MultiHeadStageTable`].
///
/// When the input layer deferred a head's capacity to autosizing (pre-build
/// inspection), `heating_capacity_w` / `cooling_capacity_w` is `0.0` as a
/// pending placeholder; the axis-level `autosize` flag names that the build
/// has not fixed the capacity yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiHeadHeadSummary {
    /// Stable head identifier.
    pub head_id: String,
    /// Canonical zone key served by the head.
    pub zone_key: ZoneKey,
    /// Rated heating capacity `[W]`.
    pub heating_capacity_w: f64,
    /// Rated cooling capacity `[W]`.
    pub cooling_capacity_w: f64,
    /// Rated cooling sensible heat ratio.
    pub rated_shr: f64,
    /// Rated indoor fan electric power `[W]`.
    pub fan_power_w: f64,
    /// Optional allocation order.
    pub priority: Option<u32>,
}

/// Resolved stage-table and curve summary for a multi-head mini-split.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultiHeadStageTable {
    /// Cooling-axis outdoor summary.
    pub cooling: MultiHeadOutdoorAxisSummary,
    /// Heating-axis outdoor summary.
    pub heating: MultiHeadOutdoorAxisSummary,
    /// Ordered head summaries.
    pub heads: Vec<MultiHeadHeadSummary>,
}

impl MultiHeadStageTable {
    /// Build the summary from a validated typed configuration.
    #[must_use]
    pub fn from_config(config: &MultiHeadMiniSplitConfig) -> Self {
        Self {
            cooling: axis_summary(&config.cooling, config.autosize_cooling),
            heating: axis_summary(&config.heating, config.autosize_heating),
            heads: config.heads.iter().map(head_summary).collect(),
        }
    }
}

/// Build one axis summary from its outdoor model.
#[must_use]
pub fn axis_summary(
    model: &OutdoorPerformanceModel,
    autosize: bool,
) -> MultiHeadOutdoorAxisSummary {
    match model {
        OutdoorPerformanceModel::VrfSysCurve(config) => vrf_summary(config, autosize),
        OutdoorPerformanceModel::MultispeedStages(config) => {
            let top = config.rated_capacity_w();
            let capacity_ratios = config
                .stage_capacities_w
                .iter()
                .map(|cap| if top > 0.0 { cap / top } else { 0.0 })
                .collect();
            MultiHeadOutdoorAxisSummary {
                model: MultiHeadOutdoorModelKind::MultispeedStages,
                rated_capacity_w: top,
                rated_eir: config.stage_eirs.last().copied(),
                stage_capacities_w: config.stage_capacities_w.clone(),
                capacity_ratios,
                stage_eirs: config.stage_eirs.clone(),
                speed_control_mode: Some(config.speed_control_mode),
                curve_summary: None,
                autosize,
            }
        }
    }
}

fn vrf_summary(config: &VrfSysCurveAxisConfig, autosize: bool) -> MultiHeadOutdoorAxisSummary {
    MultiHeadOutdoorAxisSummary {
        model: MultiHeadOutdoorModelKind::VrfSysCurve,
        rated_capacity_w: config.rated_capacity_w,
        rated_eir: Some(config.rated_eir),
        stage_capacities_w: vec![config.rated_capacity_w],
        capacity_ratios: vec![1.0],
        stage_eirs: vec![config.rated_eir],
        speed_control_mode: None,
        curve_summary: Some(MultiHeadVrfCurveSummary {
            cap_ft: config.cap_ft,
            eir_ft: config.eir_ft,
            cap_ft_high: config.cap_ft_high,
            eir_ft_high: config.eir_ft_high,
            outdoor_temp_boundary_c: config.outdoor_temp_boundary_c,
            eir_fplr_low: config.eir_fplr_low,
            eir_fplr_high: config.eir_fplr_high,
            plf_fplr: config.plf_fplr,
            min_plr: config.min_plr,
        }),
        autosize,
    }
}

fn head_summary(head: &HeadConfig) -> MultiHeadHeadSummary {
    MultiHeadHeadSummary {
        head_id: head.head_id.clone(),
        zone_key: head.zone_key.clone(),
        heating_capacity_w: head.heating_capacity_w,
        cooling_capacity_w: head.cooling_capacity_w,
        rated_shr: head.rated_shr,
        fan_power_w: head.fan_power_w,
        priority: head.priority,
    }
}
