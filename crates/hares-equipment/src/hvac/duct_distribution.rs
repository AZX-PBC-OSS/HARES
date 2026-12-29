//! Duct distribution and multi-zone heat fraction routing for HVAC equipment.
//!
//! Extracted from `hvac_core.rs` to isolate zone heat routing from speed
//! staging and thermostat control. No speed or staging knowledge here.

use hares_physics::ashrae152::{DuctDseInput, ThermalRegainPolicy, calculate_duct_distribution};
use hares_physics::duct_model::{
    DuctAirstreamModel, DuctConditions, DuctForwardResult, DuctOperation, DuctStage,
    DuctStepContext, LinearAirstreamModel, PreparedDuctStage,
};
use hares_types::{
    DuctDistributionMode, DuctSealingUpdate, HaresError, PortContribution, PortDeclaration,
    PortSlots, ResolvedDuctDistribution, ThermalCategory, ZoneId,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::core_config::DuctConfig;
use super::helpers::parse_ashrae152_zone_type;
use super::hvac_core::HvacEquipment;

/// Standard dry-air density [kg/m^3] at 20 C and 101.325 kPa.
/// Used to convert design volumetric airflow to the duct model's mass flow.
pub(crate) const STANDARD_AIR_DENSITY_KG_M3: f64 = 1.2041;

/// Default site coordinates used when a config carries no explicit duct site.
/// Matches the legacy ANSI/ASHRAE 152 resolution defaults.
const DEFAULT_DUCT_LATITUDE_DEG: f64 = 40.0;
const DEFAULT_DUCT_LONGITUDE_DEG: f64 = -100.0;

/// Which season's duct distribution is being initialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DuctSeason {
    Heating,
    Cooling,
}

/// The resolved duct distribution tier for one equipment instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum DuctDistributionState {
    /// Pre-initializer legacy split: `1 - DSE` routes to `duct_zone_id`
    /// whenever one is configured.
    #[default]
    Legacy,
    /// Static or unity split with explicit fractions of gross output.
    Static {
        served_fraction: f64,
        duct_loss_fraction: f64,
    },
    /// Dynamic coupled duct model geometry with its corrected static fallback
    /// split for a live context whose mechanical direction is unknown. The
    /// prepared stage is rebuilt at the selected stage airflow each step.
    Dynamic {
        geometry: DuctStageGeometry,
        /// Static fallback evaluated at init but surfaced only if a live
        /// context actually needs it. Keeping the result preserves dynamic
        /// precedence when ASHRAE 152 cannot represent an extreme stage
        /// ladder that the coupled model handles directly.
        fallback: crate::Result<StaticSplit>,
    },
}

/// Duct geometry with the reference capacity and airflow that set the
/// per-capacity airflow for a selected heating stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DuctStageGeometry {
    supply_ua_w_k: f64,
    return_ua_w_k: f64,
    supply_leakage_frac: f64,
    return_leakage_frac: f64,
    interzone_mixing_kg_s: f64,
    reference_capacity_w: f64,
    reference_fan_flow_m3_s: f64,
}

impl DuctStageGeometry {
    fn stage_at_capacity(&self, capacity_w: f64) -> DuctStage {
        let airflow_m3_s = if self.reference_capacity_w > 0.0 {
            self.reference_fan_flow_m3_s * (capacity_w.max(0.0) / self.reference_capacity_w)
        } else {
            self.reference_fan_flow_m3_s
        };
        DuctStage {
            mass_flow_kg_s: airflow_m3_s * STANDARD_AIR_DENSITY_KG_M3,
            supply_ua_w_k: self.supply_ua_w_k,
            return_ua_w_k: self.return_ua_w_k,
            supply_leakage_frac: self.supply_leakage_frac,
            return_leakage_frac: self.return_leakage_frac,
            interzone_mixing_kg_s: self.interzone_mixing_kg_s,
        }
    }

    pub(crate) fn prepare_for_capacity(&self, capacity_w: f64) -> crate::Result<PreparedDuctStage> {
        self.stage_at_capacity(capacity_w).prepare()
    }

    pub(crate) fn prepare_for_flow_m3_s(
        &self,
        airflow_m3_s: f64,
    ) -> crate::Result<PreparedDuctStage> {
        DuctStage {
            mass_flow_kg_s: airflow_m3_s * STANDARD_AIR_DENSITY_KG_M3,
            supply_ua_w_k: self.supply_ua_w_k,
            return_ua_w_k: self.return_ua_w_k,
            supply_leakage_frac: self.supply_leakage_frac,
            return_leakage_frac: self.return_leakage_frac,
            interzone_mixing_kg_s: self.interzone_mixing_kg_s,
        }
        .prepare()
    }

    #[must_use]
    pub(crate) fn reference_capacity_w(&self) -> f64 {
        self.reference_capacity_w
    }

    /// Full-on duct imbalance volume flow (m^3/s) at an explicit airflow.
    #[must_use]
    pub(crate) fn duct_imbalance_m3_s_at_flow(
        &self,
        airflow_m3_s: f64,
        outdoor_air_density_kg_m3: f64,
    ) -> f64 {
        (self.supply_leakage_frac - self.return_leakage_frac).abs()
            * airflow_m3_s
            * STANDARD_AIR_DENSITY_KG_M3
            / outdoor_air_density_kg_m3
    }

    /// Full-on duct imbalance volume flow (m^3/s) driven by a stage capacity.
    #[must_use]
    pub(crate) fn duct_imbalance_m3_s_at_capacity(
        &self,
        capacity_w: f64,
        outdoor_air_density_kg_m3: f64,
    ) -> f64 {
        let stage = self.stage_at_capacity(capacity_w);
        (self.supply_leakage_frac - self.return_leakage_frac).abs() * stage.mass_flow_kg_s
            / outdoor_air_density_kg_m3
    }
}

/// Inputs the shared duct distribution initializer needs from the equipment's
/// resolved capacity and airflow.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DuctDistributionInputs {
    pub season: DuctSeason,
    pub capacity_w: f64,
    pub fan_flow_m3_s: f64,
    pub n_speeds: u8,
    pub capacity_low_w: Option<f64>,
    pub fan_flow_low_m3_s: Option<f64>,
    pub is_heat_pump: bool,
}

/// Live duct-model resolution for the current step.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DynamicDuctResolution {
    Dynamic {
        stage: PreparedDuctStage,
        conditions: DuctConditions,
        context: DuctStepContext,
    },
    StaticFallback {
        served_fraction: f64,
        duct_loss_fraction: f64,
    },
}

/// Geometry and live conditions for a dynamic-duct unit, before a stage
/// airflow is chosen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DynamicDuctModel {
    pub geometry: DuctStageGeometry,
    pub conditions: DuctConditions,
    pub context: DuctStepContext,
}

/// Base dynamic-duct resolution: either the live model ready to prepare at a
/// stage airflow, or the corrected static fallback when the mechanical
/// ventilation direction is unknown.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DynamicDuctBase {
    Dynamic(DynamicDuctModel),
    StaticFallback {
        served_fraction: f64,
        duct_loss_fraction: f64,
    },
}

/// Physical delivery produced by the dynamic duct model for one step.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DynamicDuctDelivery {
    pub served_sensible_w: f64,
    pub served_latent_w: f64,
    pub duct_zone_sensible_w: f64,
    pub duct_zone_latent_w: f64,
    pub infiltration_sensible_w: f64,
    /// Nonnegative duct-loss telemetry: the pre-duct airstream loss in the
    /// active delivery direction, clamped at zero when the net exchange is a
    /// gain (`HVAC Duct Losses (W)` is a loss magnitude, never a gain).
    pub duct_loss_w: f64,
    pub held_off: bool,
}

/// The nonnegative `HVAC Duct Losses (W)` telemetry value for a dynamic duct
/// delivery.
///
/// The signed pre-duct-minus-delivery value already includes duct conduction,
/// leakage, outdoor makeup, infiltration, and interzone mixing. Clamp it at
/// zero so a net gain is never published as a loss. A smaller heat gain in
/// the duct zone must not hide a larger net loss elsewhere in the delivery.
/// Non-finite values pass through unchanged so the telemetry latch can reject
/// them instead of publishing a plausible zero.
pub(crate) fn directional_duct_loss_w(net_loss_w: f64) -> f64 {
    if net_loss_w.is_finite() {
        net_loss_w.max(0.0)
    } else {
        net_loss_w
    }
}

/// A static ASHRAE 152 split as fractions of gross output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StaticSplit {
    served_fraction: f64,
    duct_loss_fraction: f64,
}

fn parse_duct_zone_type(
    duct: &DuctConfig,
) -> crate::Result<Option<hares_physics::ashrae152::Ashrae152ZoneType>> {
    let Some(raw) = duct.duct_zone_type.as_deref() else {
        return Ok(None);
    };
    let zone_type = parse_ashrae152_zone_type(raw).ok_or_else(|| {
        HaresError::Equipment(format!(
            "unrecognized duct_zone_type '{raw}': expected an ASHRAE 152 duct zone type"
        ))
    })?;
    Ok(Some(zone_type))
}

fn static_duct_split(
    duct: &DuctConfig,
    inputs: &DuctDistributionInputs,
    duct_zone_modeled: bool,
) -> crate::Result<Option<StaticSplit>> {
    let Some(zone_type) = parse_duct_zone_type(duct)? else {
        return Ok(None);
    };
    if inputs.capacity_w <= 0.0 || inputs.fan_flow_m3_s <= 0.0 {
        return Ok(Some(StaticSplit {
            served_fraction: 1.0,
            duct_loss_fraction: 0.0,
        }));
    }
    let house_volume_m3 = duct.duct_house_volume_m3.ok_or_else(|| {
        HaresError::Equipment(
            "duct_zone_type is set but duct_house_volume_m3 is not; the duct \
             distribution efficiency needs the conditioned volume"
                .to_string(),
        )
    })?;
    if !house_volume_m3.is_finite() || house_volume_m3 <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "duct_house_volume_m3 must be finite and positive, got {house_volume_m3}"
        )));
    }
    let is_heating = inputs.season == DuctSeason::Heating;
    let (default_supply_class, default_return_class) = zone_type.default_leakage_class(is_heating);
    let (supply_leakage_frac, supply_leakage_class) = match duct.duct_supply_leakage_frac {
        Some(frac) => (frac, None),
        None => (0.0, Some(default_supply_class)),
    };
    let (return_leakage_frac, return_leakage_class) = match duct.duct_return_leakage_frac {
        Some(frac) => (frac, None),
        None => (0.0, Some(default_return_class)),
    };
    let supply_area_m2 = duct.duct_supply_area_m2.unwrap_or(0.0);
    let supply_r_nominal_m2_k_w = duct.duct_supply_r_m2_k_w.unwrap_or(0.0);
    let return_area_m2 = duct.duct_return_area_m2.unwrap_or(0.0);
    let return_r_nominal_m2_k_w = duct.duct_return_r_m2_k_w.unwrap_or(0.0);
    if !supply_area_m2.is_finite()
        || supply_area_m2 < 0.0
        || !supply_r_nominal_m2_k_w.is_finite()
        || supply_r_nominal_m2_k_w < 0.0
        || !return_area_m2.is_finite()
        || return_area_m2 < 0.0
        || !return_r_nominal_m2_k_w.is_finite()
        || return_r_nominal_m2_k_w < 0.0
    {
        return Err(HaresError::Equipment(
            "duct surface areas and R-values must be finite and non-negative".to_string(),
        ));
    }
    let dse_input = DuctDseInput {
        zone_type,
        latitude_deg: duct.duct_latitude_deg.unwrap_or(DEFAULT_DUCT_LATITUDE_DEG),
        longitude_deg: duct
            .duct_longitude_deg
            .unwrap_or(DEFAULT_DUCT_LONGITUDE_DEG),
        house_volume_m3,
        supply_leakage_frac,
        supply_leakage_class,
        supply_area_m2,
        supply_r_nominal_m2_k_w,
        return_leakage_frac,
        return_leakage_class,
        return_area_m2,
        return_r_nominal_m2_k_w,
        is_heating,
        capacity_w: inputs.capacity_w,
        fan_flow_m3_s: inputs.fan_flow_m3_s,
        n_speeds: inputs.n_speeds,
        capacity_low_w: inputs.capacity_low_w,
        fan_flow_low_m3_s: inputs.fan_flow_low_m3_s,
        is_heat_pump: inputs.is_heat_pump,
        burial_depth_m: None,
        soil_conductivity_w_m_k: None,
    };
    let policy = if duct_zone_modeled {
        ThermalRegainPolicy::AlreadyModeled
    } else {
        ThermalRegainPolicy::Credit
    };
    let split = calculate_duct_distribution(&dse_input, policy)?;
    Ok(Some(StaticSplit {
        served_fraction: split.served_fraction,
        duct_loss_fraction: split.duct_fraction,
    }))
}

fn dynamic_geometry_from_config(
    duct: &DuctConfig,
    inputs: &DuctDistributionInputs,
) -> crate::Result<Option<DuctStageGeometry>> {
    if parse_duct_zone_type(duct)?.is_none() {
        return Ok(None);
    }
    let (
        Some(supply_ua_w_k),
        Some(return_ua_w_k),
        Some(supply_leakage_frac),
        Some(return_leakage_frac),
        Some(house_volume_m3),
    ) = (
        duct.duct_supply_ua_w_k,
        duct.duct_return_ua_w_k,
        duct.duct_supply_leakage_frac,
        duct.duct_return_leakage_frac,
        duct.duct_house_volume_m3,
    )
    else {
        return Ok(None);
    };
    if !house_volume_m3.is_finite() || house_volume_m3 <= 0.0 {
        return Ok(None);
    }
    if !inputs.fan_flow_m3_s.is_finite() || inputs.fan_flow_m3_s <= 0.0 {
        return Ok(None);
    }
    let geometry = DuctStageGeometry {
        supply_ua_w_k,
        return_ua_w_k,
        supply_leakage_frac,
        return_leakage_frac,
        // The configuration carries no separate interzone airflow rate;
        // duct leakage and envelope infiltration carry the coupling.
        interzone_mixing_kg_s: 0.0,
        reference_capacity_w: inputs.capacity_w,
        reference_fan_flow_m3_s: inputs.fan_flow_m3_s,
    };
    geometry.prepare_for_capacity(inputs.capacity_w)?;
    Ok(Some(geometry))
}

/// Serializable snapshot of [`DuctConfig`] with explicit postcard-safe fields
/// and no serde defaults or skip attributes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct DuctConfigSnapshot {
    pub(crate) dse_heat: Option<f64>,
    pub(crate) dse_cool: Option<f64>,
    pub(crate) airflow_m3_s_per_w: Option<f64>,
    pub(crate) duct_zone_id: Option<u16>,
    pub(crate) duct_house_volume_m3: Option<f64>,
    pub(crate) duct_supply_leakage_frac: Option<f64>,
    pub(crate) duct_supply_area_m2: Option<f64>,
    pub(crate) duct_supply_r_m2_k_w: Option<f64>,
    pub(crate) duct_supply_ua_w_k: Option<f64>,
    pub(crate) duct_return_leakage_frac: Option<f64>,
    pub(crate) duct_return_area_m2: Option<f64>,
    pub(crate) duct_return_r_m2_k_w: Option<f64>,
    pub(crate) duct_return_ua_w_k: Option<f64>,
    pub(crate) duct_zone_type: Option<String>,
    pub(crate) duct_latitude_deg: Option<f64>,
    pub(crate) duct_longitude_deg: Option<f64>,
}

impl DuctConfigSnapshot {
    fn capture(config: &DuctConfig) -> Self {
        Self {
            dse_heat: config.dse_heat,
            dse_cool: config.dse_cool,
            airflow_m3_s_per_w: config.airflow_m3_s_per_w,
            duct_zone_id: config.duct_zone_id,
            duct_house_volume_m3: config.duct_house_volume_m3,
            duct_supply_leakage_frac: config.duct_supply_leakage_frac,
            duct_supply_area_m2: config.duct_supply_area_m2,
            duct_supply_r_m2_k_w: config.duct_supply_r_m2_k_w,
            duct_supply_ua_w_k: config.duct_supply_ua_w_k,
            duct_return_leakage_frac: config.duct_return_leakage_frac,
            duct_return_area_m2: config.duct_return_area_m2,
            duct_return_r_m2_k_w: config.duct_return_r_m2_k_w,
            duct_return_ua_w_k: config.duct_return_ua_w_k,
            duct_zone_type: config.duct_zone_type.clone(),
            duct_latitude_deg: config.duct_latitude_deg,
            duct_longitude_deg: config.duct_longitude_deg,
        }
    }

    fn into_config(self) -> DuctConfig {
        DuctConfig {
            dse_heat: self.dse_heat,
            dse_cool: self.dse_cool,
            airflow_m3_s_per_w: self.airflow_m3_s_per_w,
            duct_zone_id: self.duct_zone_id,
            duct_house_volume_m3: self.duct_house_volume_m3,
            duct_supply_leakage_frac: self.duct_supply_leakage_frac,
            duct_supply_area_m2: self.duct_supply_area_m2,
            duct_supply_r_m2_k_w: self.duct_supply_r_m2_k_w,
            duct_supply_ua_w_k: self.duct_supply_ua_w_k,
            duct_return_leakage_frac: self.duct_return_leakage_frac,
            duct_return_area_m2: self.duct_return_area_m2,
            duct_return_r_m2_k_w: self.duct_return_r_m2_k_w,
            duct_return_ua_w_k: self.duct_return_ua_w_k,
            duct_zone_type: self.duct_zone_type,
            duct_latitude_deg: self.duct_latitude_deg,
            duct_longitude_deg: self.duct_longitude_deg,
        }
    }
}

/// Serializable snapshot of [`DuctDistributionInputs`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct DuctDistributionInputsSnapshot {
    pub(crate) season: DuctSeason,
    pub(crate) capacity_w: f64,
    pub(crate) fan_flow_m3_s: f64,
    pub(crate) n_speeds: u8,
    pub(crate) capacity_low_w: Option<f64>,
    pub(crate) fan_flow_low_m3_s: Option<f64>,
    pub(crate) is_heat_pump: bool,
}

impl DuctDistributionInputsSnapshot {
    fn capture(inputs: &DuctDistributionInputs) -> Self {
        Self {
            season: inputs.season,
            capacity_w: inputs.capacity_w,
            fan_flow_m3_s: inputs.fan_flow_m3_s,
            n_speeds: inputs.n_speeds,
            capacity_low_w: inputs.capacity_low_w,
            fan_flow_low_m3_s: inputs.fan_flow_low_m3_s,
            is_heat_pump: inputs.is_heat_pump,
        }
    }

    fn into_inputs(self) -> DuctDistributionInputs {
        DuctDistributionInputs {
            season: self.season,
            capacity_w: self.capacity_w,
            fan_flow_m3_s: self.fan_flow_m3_s,
            n_speeds: self.n_speeds,
            capacity_low_w: self.capacity_low_w,
            fan_flow_low_m3_s: self.fan_flow_low_m3_s,
            is_heat_pump: self.is_heat_pump,
        }
    }
}

/// Serializable snapshot of [`DuctStageGeometry`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct DuctGeometrySnapshot {
    pub(crate) supply_ua_w_k: f64,
    pub(crate) return_ua_w_k: f64,
    pub(crate) supply_leakage_frac: f64,
    pub(crate) return_leakage_frac: f64,
    pub(crate) interzone_mixing_kg_s: f64,
    pub(crate) reference_capacity_w: f64,
    pub(crate) reference_fan_flow_m3_s: f64,
}

impl DuctGeometrySnapshot {
    fn capture(geometry: &DuctStageGeometry) -> Self {
        Self {
            supply_ua_w_k: geometry.supply_ua_w_k,
            return_ua_w_k: geometry.return_ua_w_k,
            supply_leakage_frac: geometry.supply_leakage_frac,
            return_leakage_frac: geometry.return_leakage_frac,
            interzone_mixing_kg_s: geometry.interzone_mixing_kg_s,
            reference_capacity_w: geometry.reference_capacity_w,
            reference_fan_flow_m3_s: geometry.reference_fan_flow_m3_s,
        }
    }

    fn into_geometry(self) -> DuctStageGeometry {
        DuctStageGeometry {
            supply_ua_w_k: self.supply_ua_w_k,
            return_ua_w_k: self.return_ua_w_k,
            supply_leakage_frac: self.supply_leakage_frac,
            return_leakage_frac: self.return_leakage_frac,
            interzone_mixing_kg_s: self.interzone_mixing_kg_s,
            reference_capacity_w: self.reference_capacity_w,
            reference_fan_flow_m3_s: self.reference_fan_flow_m3_s,
        }
    }
}

/// Serializable snapshot of a resolved [`StaticSplit`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StaticSplitSnapshot {
    pub(crate) served_fraction: f64,
    pub(crate) duct_loss_fraction: f64,
}

/// The typed category of a persisted dynamic-duct static-fallback error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DuctFallbackErrorKind {
    Physics,
    Equipment,
}

/// Serializable mirror of a dynamic unit's `Result<StaticSplit, HaresError>`
/// fallback without serializing `Result` or a live error value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum DuctFallbackSnapshot {
    Ok(StaticSplitSnapshot),
    Err {
        kind: DuctFallbackErrorKind,
        message: String,
    },
}

/// Serializable snapshot of [`DuctDistributionState`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) enum DuctDistributionStateSnapshot {
    #[default]
    Legacy,
    Static {
        served_fraction: f64,
        duct_loss_fraction: f64,
    },
    Dynamic {
        geometry: DuctGeometrySnapshot,
        fallback: DuctFallbackSnapshot,
    },
}

/// The full postcard-safe duct-distribution checkpoint payload embedded in the
/// per-equipment HVAC blobs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct DuctDistributionSnapshot {
    pub(crate) distribution: DuctDistributionStateSnapshot,
    pub(crate) config: DuctConfigSnapshot,
    pub(crate) inputs: Option<DuctDistributionInputsSnapshot>,
    pub(crate) sealing_supported: bool,
}

fn with_duct_context(err: HaresError, equipment_name: &str) -> HaresError {
    match err {
        HaresError::Equipment(message) if !message.starts_with(equipment_name) => {
            HaresError::Equipment(format!("{equipment_name}: {message}"))
        }
        HaresError::Physics(message) => HaresError::Physics(format!("{equipment_name}: {message}")),
        other => other,
    }
}

impl DuctDistributionSnapshot {
    fn capture(hvac: &HvacEquipment) -> Self {
        let distribution = match &hvac.duct_distribution {
            DuctDistributionState::Legacy => DuctDistributionStateSnapshot::Legacy,
            DuctDistributionState::Static {
                served_fraction,
                duct_loss_fraction,
            } => DuctDistributionStateSnapshot::Static {
                served_fraction: *served_fraction,
                duct_loss_fraction: *duct_loss_fraction,
            },
            DuctDistributionState::Dynamic { geometry, fallback } => {
                DuctDistributionStateSnapshot::Dynamic {
                    geometry: DuctGeometrySnapshot::capture(geometry),
                    fallback: match fallback {
                        Ok(split) => DuctFallbackSnapshot::Ok(StaticSplitSnapshot {
                            served_fraction: split.served_fraction,
                            duct_loss_fraction: split.duct_loss_fraction,
                        }),
                        Err(err) => {
                            let (kind, message) = match err {
                                HaresError::Physics(message) => {
                                    (DuctFallbackErrorKind::Physics, message.clone())
                                }
                                HaresError::Equipment(message) => {
                                    (DuctFallbackErrorKind::Equipment, message.clone())
                                }
                                other => (DuctFallbackErrorKind::Equipment, other.to_string()),
                            };
                            DuctFallbackSnapshot::Err { kind, message }
                        }
                    },
                }
            }
        };
        Self {
            distribution,
            config: DuctConfigSnapshot::capture(&hvac.duct_config),
            inputs: hvac
                .duct_inputs
                .as_ref()
                .map(DuctDistributionInputsSnapshot::capture),
            sealing_supported: hvac.duct_sealing_supported,
        }
    }
}

/// A checkpoint duct snapshot whose every fallible check has passed, ready for
/// infallible commit into the live HVAC equipment.
pub(crate) struct ValidatedDuctSnapshot {
    distribution: DuctDistributionState,
    config: DuctConfig,
    inputs: Option<DuctDistributionInputs>,
    sealing_supported: bool,
    served_zone: ZoneId,
}

fn require_finite(name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() {
        return Err(HaresError::Equipment(format!(
            "duct snapshot {name} must be finite, got {value}"
        )));
    }
    Ok(())
}

fn require_fraction(name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "duct snapshot {name} must be finite and in [0.0, 1.0], got {value}"
        )));
    }
    Ok(())
}

fn require_leakage(name: &str, value: f64) -> crate::Result<()> {
    if !value.is_finite() || !(0.0..1.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "duct snapshot {name} must be finite and in [0.0, 1.0), got {value}"
        )));
    }
    Ok(())
}

impl DuctDistributionSnapshot {
    fn into_validated(
        self,
        config_name: &str,
        served_zone: Option<ZoneId>,
    ) -> crate::Result<ValidatedDuctSnapshot> {
        let served_zone = served_zone.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{config_name}: cannot restore a duct snapshot without a resolved served zone"
            ))
        })?;
        let config = self.config.into_config();
        config.validate(config_name)?;
        for (name, value) in [
            ("dse_heat", config.dse_heat),
            ("dse_cool", config.dse_cool),
            ("airflow_m3_s_per_w", config.airflow_m3_s_per_w),
            ("duct_house_volume_m3", config.duct_house_volume_m3),
            ("duct_supply_area_m2", config.duct_supply_area_m2),
            ("duct_supply_r_m2_k_w", config.duct_supply_r_m2_k_w),
            ("duct_return_area_m2", config.duct_return_area_m2),
            ("duct_return_r_m2_k_w", config.duct_return_r_m2_k_w),
        ] {
            if let Some(value) = value {
                require_finite(name, value)?;
            }
        }
        for (name, value) in [
            ("duct_supply_leakage_frac", config.duct_supply_leakage_frac),
            ("duct_return_leakage_frac", config.duct_return_leakage_frac),
        ] {
            if let Some(value) = value {
                require_leakage(name, value)?;
            }
        }
        for (name, value) in [
            ("duct_supply_area_m2", config.duct_supply_area_m2),
            ("duct_supply_r_m2_k_w", config.duct_supply_r_m2_k_w),
            ("duct_return_area_m2", config.duct_return_area_m2),
            ("duct_return_r_m2_k_w", config.duct_return_r_m2_k_w),
        ] {
            if let Some(value) = value
                && value < 0.0
            {
                return Err(HaresError::Equipment(format!(
                    "duct snapshot {name} must be non-negative, got {value}"
                )));
            }
        }
        if let Some(volume) = config.duct_house_volume_m3
            && volume <= 0.0
        {
            return Err(HaresError::Equipment(format!(
                "duct snapshot duct_house_volume_m3 must be positive, got {volume}"
            )));
        }
        let inputs = match self.inputs {
            Some(inputs) => {
                require_finite("inputs.capacity_w", inputs.capacity_w)?;
                require_finite("inputs.fan_flow_m3_s", inputs.fan_flow_m3_s)?;
                if inputs.capacity_w < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "duct snapshot inputs.capacity_w must be non-negative, got {}",
                        inputs.capacity_w
                    )));
                }
                if inputs.fan_flow_m3_s < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "duct snapshot inputs.fan_flow_m3_s must be non-negative, got {}",
                        inputs.fan_flow_m3_s
                    )));
                }
                if let Some(value) = inputs.capacity_low_w {
                    require_finite("inputs.capacity_low_w", value)?;
                }
                if let Some(value) = inputs.fan_flow_low_m3_s {
                    require_finite("inputs.fan_flow_low_m3_s", value)?;
                }
                Some(inputs.into_inputs())
            }
            None => None,
        };
        let distribution = match self.distribution {
            DuctDistributionStateSnapshot::Legacy => DuctDistributionState::Legacy,
            DuctDistributionStateSnapshot::Static {
                served_fraction,
                duct_loss_fraction,
            } => {
                require_fraction("served_fraction", served_fraction)?;
                require_fraction("duct_loss_fraction", duct_loss_fraction)?;
                if served_fraction + duct_loss_fraction > 1.0 + 1e-12 {
                    return Err(HaresError::Equipment(format!(
                        "duct snapshot served_fraction + duct_loss_fraction must not exceed \
                         1.0, got {served_fraction} + {duct_loss_fraction}"
                    )));
                }
                DuctDistributionState::Static {
                    served_fraction,
                    duct_loss_fraction,
                }
            }
            DuctDistributionStateSnapshot::Dynamic { geometry, fallback } => {
                for (name, value) in [
                    ("geometry.supply_ua_w_k", geometry.supply_ua_w_k),
                    ("geometry.return_ua_w_k", geometry.return_ua_w_k),
                    (
                        "geometry.interzone_mixing_kg_s",
                        geometry.interzone_mixing_kg_s,
                    ),
                    (
                        "geometry.reference_capacity_w",
                        geometry.reference_capacity_w,
                    ),
                    (
                        "geometry.reference_fan_flow_m3_s",
                        geometry.reference_fan_flow_m3_s,
                    ),
                ] {
                    require_finite(name, value)?;
                }
                if geometry.supply_ua_w_k < 0.0
                    || geometry.return_ua_w_k < 0.0
                    || geometry.interzone_mixing_kg_s < 0.0
                    || geometry.reference_capacity_w < 0.0
                    || geometry.reference_fan_flow_m3_s <= 0.0
                {
                    return Err(HaresError::Equipment(
                        "duct snapshot dynamic geometry carries an out-of-range magnitude"
                            .to_string(),
                    ));
                }
                require_leakage("geometry.supply_leakage_frac", geometry.supply_leakage_frac)?;
                require_leakage("geometry.return_leakage_frac", geometry.return_leakage_frac)?;
                let geometry = geometry.into_geometry();
                geometry.prepare_for_capacity(geometry.reference_capacity_w)?;
                let fallback = match fallback {
                    DuctFallbackSnapshot::Ok(split) => {
                        require_fraction("fallback.served_fraction", split.served_fraction)?;
                        require_fraction("fallback.duct_loss_fraction", split.duct_loss_fraction)?;
                        if split.served_fraction + split.duct_loss_fraction > 1.0 + 1e-12 {
                            return Err(HaresError::Equipment(format!(
                                "duct snapshot fallback served_fraction + duct_loss_fraction \
                                 must not exceed 1.0, got {} + {}",
                                split.served_fraction, split.duct_loss_fraction
                            )));
                        }
                        Ok(StaticSplit {
                            served_fraction: split.served_fraction,
                            duct_loss_fraction: split.duct_loss_fraction,
                        })
                    }
                    DuctFallbackSnapshot::Err { kind, message } => Err(match kind {
                        DuctFallbackErrorKind::Physics => HaresError::Physics(message),
                        DuctFallbackErrorKind::Equipment => HaresError::Equipment(message),
                    }),
                };
                DuctDistributionState::Dynamic { geometry, fallback }
            }
        };
        // A resolved loss needs somewhere to go. Valid captures always carry
        // a distinct modeled duct zone for dynamic geometry and for a static
        // split with a positive duct-loss fraction. Reject a hand-edited
        // snapshot that would otherwise make the thermal writer drop that
        // loss silently.
        let has_distinct_duct_zone = config
            .duct_zone_id
            .map(ZoneId)
            .is_some_and(|zone| zone != served_zone);
        let invalid_loss_routing = match &distribution {
            DuctDistributionState::Static {
                duct_loss_fraction, ..
            } => *duct_loss_fraction > 0.0 && !has_distinct_duct_zone,
            DuctDistributionState::Dynamic { .. } => !has_distinct_duct_zone,
            DuctDistributionState::Legacy => false,
        };
        if invalid_loss_routing {
            return Err(HaresError::Equipment(
                "duct snapshot resolved loss routing requires a distinct duct zone".to_string(),
            ));
        }
        if self.sealing_supported
            && (matches!(distribution, DuctDistributionState::Legacy) || inputs.is_none())
        {
            return Err(HaresError::Equipment(
                "duct snapshot declares live duct-sealing support without a resolved \
                 distribution and design inputs"
                    .to_string(),
            ));
        }
        if !matches!(distribution, DuctDistributionState::Legacy) && inputs.is_none() {
            return Err(HaresError::Equipment(
                "duct snapshot carries a resolved distribution without its design inputs"
                    .to_string(),
            ));
        }
        Ok(ValidatedDuctSnapshot {
            distribution,
            config,
            inputs,
            sealing_supported: self.sealing_supported,
            served_zone,
        })
    }
}

fn recompute_duct_ua(
    side: &str,
    old_ua: f64,
    old_r: Option<f64>,
    area: Option<f64>,
    new_r: f64,
) -> crate::Result<f64> {
    if !old_ua.is_finite() || old_ua < 0.0 {
        return Err(HaresError::Equipment(format!(
            "cannot recompute {side} duct UA from R-value {new_r}: prior UA \
             {old_ua} is not finite and non-negative"
        )));
    }
    if old_ua == 0.0 {
        // A zero prior conductance is already the perfectly insulated limit;
        // keep it at zero rather than inventing a positive loss.
        return Ok(0.0);
    }
    if old_r == Some(new_r) {
        return Ok(old_ua);
    }
    if let Some(area) = area
        && area.is_finite()
        && area > 0.0
    {
        let film_delta = (area / old_ua - old_r.unwrap_or(0.0)).max(0.0);
        let resistance = new_r + film_delta;
        if resistance.is_finite() && resistance > 0.0 {
            let ua = area / resistance;
            if ua.is_finite() && ua > 0.0 {
                return Ok(ua);
            }
        }
    }
    if let Some(old_r) = old_r
        && old_r.is_finite()
        && old_r > 0.0
    {
        let ua = old_ua * (old_r / new_r);
        if ua.is_finite() && ua > 0.0 {
            return Ok(ua);
        }
    }
    Err(HaresError::Equipment(format!(
        "cannot recompute {side} duct UA from R-value {new_r}: prior UA {old_ua}, \
         prior R {old_r:?}, and area {area:?} do not determine a finite positive \
         conductance"
    )))
}

impl HvacEquipment {
    /// Shared four-tier duct distribution initializer.
    ///
    /// Precedence:
    /// 1. explicit per-season `dse_heat`/`dse_cool` override: `DE = DSE`, the
    ///    `(1 - DSE)` share is discarded outdoors with no duct-zone loss;
    /// 2. dynamic coupled model for one modeled unconditioned duct zone with
    ///    complete geometry;
    /// 3. corrected static ASHRAE 152 `AlreadyModeled` for a modeled duct zone
    ///    or `Credit` for an unmodeled one;
    /// 4. unity `1.0` for conditioned-space or absent ducts.
    pub(crate) fn init_duct_distribution(
        &mut self,
        duct: &DuctConfig,
        inputs: &DuctDistributionInputs,
    ) -> crate::Result<()> {
        let state = self.resolve_duct_distribution_state(duct, inputs)?;
        self.duct_config = duct.clone();
        self.duct_inputs = Some(*inputs);
        self.duct_sealing_supported = true;
        self.duct_step_context_received = false;
        self.commit_duct_distribution_config();
        self.commit_duct_distribution_state(state);
        self.config.zone_heat_fractions =
            self.compute_zone_heat_fractions(self.config.served_zone()?);
        self.duct_initial = DuctDistributionSnapshot::capture(self);
        self.duct_modified = false;
        Ok(())
    }

    /// Marks a ductless HVAC unit (Room AC, mini-split) as rejecting live
    /// duct-sealing updates while keeping its resolved unity distribution for
    /// physics and checkpoint round-tripping; [`Self::duct_distribution`]
    /// reports `None` on read-back.
    pub(crate) fn disable_duct_sealing(&mut self) {
        self.duct_sealing_supported = false;
        self.duct_initial.sealing_supported = false;
    }

    /// Whether this unit accepts live duct-sealing updates.
    #[must_use]
    pub(crate) fn supports_duct_sealing(&self) -> bool {
        self.duct_sealing_supported
    }

    fn resolve_duct_distribution_state(
        &self,
        duct: &DuctConfig,
        inputs: &DuctDistributionInputs,
    ) -> crate::Result<DuctDistributionState> {
        let served_zone = self.config.served_zone()?;
        let duct_zone = duct.duct_zone_id.map(ZoneId);
        let explicit_dse = match inputs.season {
            DuctSeason::Heating => duct.dse_heat,
            DuctSeason::Cooling => duct.dse_cool,
        }
        .map(|dse| dse.clamp(0.0, 1.0));

        let state = if let Some(dse) = explicit_dse {
            DuctDistributionState::Static {
                served_fraction: dse,
                duct_loss_fraction: 0.0,
            }
        } else if duct_zone == Some(served_zone) {
            DuctDistributionState::Static {
                served_fraction: 1.0,
                duct_loss_fraction: 0.0,
            }
        } else if let Some(_duct_zone) = duct_zone {
            if let Some(geometry) = dynamic_geometry_from_config(duct, inputs)? {
                let fallback = static_duct_split(duct, inputs, true).map(|split| {
                    split.unwrap_or(StaticSplit {
                        served_fraction: 1.0,
                        duct_loss_fraction: 0.0,
                    })
                });
                DuctDistributionState::Dynamic { geometry, fallback }
            } else if let Some(split) = static_duct_split(duct, inputs, true)? {
                DuctDistributionState::Static {
                    served_fraction: split.served_fraction,
                    duct_loss_fraction: split.duct_loss_fraction,
                }
            } else {
                DuctDistributionState::Static {
                    served_fraction: 1.0,
                    duct_loss_fraction: 0.0,
                }
            }
        } else if let Some(split) = static_duct_split(duct, inputs, false)? {
            DuctDistributionState::Static {
                served_fraction: split.served_fraction,
                duct_loss_fraction: 0.0,
            }
        } else {
            DuctDistributionState::Static {
                served_fraction: 1.0,
                duct_loss_fraction: 0.0,
            }
        };
        Ok(state)
    }

    fn commit_duct_distribution_config(&mut self) {
        self.config.duct_zone_id = self.duct_config.duct_zone_id.map(ZoneId);
    }

    fn commit_duct_distribution_state(&mut self, state: DuctDistributionState) {
        self.config.duct_dse = match &state {
            DuctDistributionState::Static {
                served_fraction, ..
            } => *served_fraction,
            DuctDistributionState::Dynamic { .. } => 1.0,
            DuctDistributionState::Legacy => self.config.duct_dse,
        };
        self.duct_distribution = state;
    }

    fn readback_for(
        &self,
        duct_config: &DuctConfig,
        state: &DuctDistributionState,
    ) -> ResolvedDuctDistribution {
        let effective = match state {
            DuctDistributionState::Static {
                served_fraction, ..
            } => *served_fraction,
            DuctDistributionState::Dynamic { .. } => 1.0,
            DuctDistributionState::Legacy => self.effective_duct_dse(),
        };
        let (served_fraction, duct_loss_fraction, fallback_served_fraction) = match state {
            DuctDistributionState::Legacy => {
                let duct_zone = duct_config.duct_zone_id.map(ZoneId);
                let duct_loss = if duct_zone.is_some_and(|zone| Some(zone) != self.config.zone_id) {
                    (1.0 - effective).max(0.0)
                } else {
                    0.0
                };
                (effective, duct_loss, None)
            }
            DuctDistributionState::Static {
                served_fraction,
                duct_loss_fraction,
            } => (*served_fraction, *duct_loss_fraction, None),
            DuctDistributionState::Dynamic { fallback, .. } => (
                1.0,
                0.0,
                match fallback {
                    Ok(split) => Some(split.served_fraction),
                    Err(_) => None,
                },
            ),
        };
        let (supply_ua_w_k, return_ua_w_k) = match state {
            DuctDistributionState::Dynamic { geometry, .. } => {
                (geometry.supply_ua_w_k, geometry.return_ua_w_k)
            }
            _ => (
                duct_config.duct_supply_ua_w_k.unwrap_or(0.0),
                duct_config.duct_return_ua_w_k.unwrap_or(0.0),
            ),
        };
        ResolvedDuctDistribution {
            mode: match state {
                DuctDistributionState::Legacy => DuctDistributionMode::Legacy,
                DuctDistributionState::Static { .. } => DuctDistributionMode::Static,
                DuctDistributionState::Dynamic { .. } => DuctDistributionMode::Dynamic,
            },
            effective_duct_dse: effective,
            served_fraction,
            duct_loss_fraction,
            supply_leakage_frac: duct_config.duct_supply_leakage_frac.unwrap_or(0.0),
            return_leakage_frac: duct_config.duct_return_leakage_frac.unwrap_or(0.0),
            supply_r_m2_k_w: duct_config.duct_supply_r_m2_k_w.unwrap_or(0.0),
            return_r_m2_k_w: duct_config.duct_return_r_m2_k_w.unwrap_or(0.0),
            supply_ua_w_k,
            return_ua_w_k,
            fallback_served_fraction,
        }
    }

    /// The full resolved duct distribution read-back for this unit.
    #[must_use]
    pub(crate) fn duct_readback(&self) -> ResolvedDuctDistribution {
        self.readback_for(&self.duct_config, &self.duct_distribution)
    }

    /// The equipment-facing duct distribution read-back: `None` for a
    /// ductless unit that does not support live duct sealing, keeping the
    /// `duct_distribution().is_some() == supports_duct_sealing()` invariant.
    #[must_use]
    pub(crate) fn duct_distribution(&self) -> Option<ResolvedDuctDistribution> {
        self.duct_sealing_supported.then(|| self.duct_readback())
    }

    fn plan_duct_sealing_update(
        &self,
        update: DuctSealingUpdate,
    ) -> crate::Result<(
        DuctConfig,
        DuctDistributionInputs,
        DuctDistributionState,
        ResolvedDuctDistribution,
    )> {
        update.validate()?;
        if !self.duct_sealing_supported {
            return Err(HaresError::Equipment(format!(
                "{}: this equipment has no duct distribution to update",
                self.config.name
            )));
        }
        let inputs = self.duct_inputs.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: no retained duct design inputs to resolve a duct sealing update",
                self.config.name
            ))
        })?;
        let mut candidate = self.duct_config.clone();
        if let Some(value) = update.supply_leakage_frac {
            candidate.duct_supply_leakage_frac = Some(value);
        }
        if let Some(value) = update.return_leakage_frac {
            candidate.duct_return_leakage_frac = Some(value);
        }
        if let Some(value) = update.dse {
            match inputs.season {
                DuctSeason::Heating => candidate.dse_heat = Some(value),
                DuctSeason::Cooling => candidate.dse_cool = Some(value),
            }
        }
        // A unit with a retained UA recomputes it on every R-value change so
        // the result is independent of update order: an R-value update on a
        // latent-dynamic unit (geometry complete, leakage not yet configured)
        // must leave UA consistent with the new R before leakage activation.
        if let Some(new_r) = update.supply_r_m2_k_w {
            if let Some(old_ua) = candidate.duct_supply_ua_w_k {
                candidate.duct_supply_ua_w_k = Some(recompute_duct_ua(
                    "supply",
                    old_ua,
                    candidate.duct_supply_r_m2_k_w,
                    candidate.duct_supply_area_m2,
                    new_r,
                )?);
            }
            candidate.duct_supply_r_m2_k_w = Some(new_r);
        }
        if let Some(new_r) = update.return_r_m2_k_w {
            if let Some(old_ua) = candidate.duct_return_ua_w_k {
                candidate.duct_return_ua_w_k = Some(recompute_duct_ua(
                    "return",
                    old_ua,
                    candidate.duct_return_r_m2_k_w,
                    candidate.duct_return_area_m2,
                    new_r,
                )?);
            }
            candidate.duct_return_r_m2_k_w = Some(new_r);
        }
        candidate.validate(&self.config.name)?;
        let state = self.resolve_duct_distribution_state(&candidate, &inputs)?;
        let readback = self.readback_for(&candidate, &state);
        Ok((candidate, inputs, state, readback))
    }

    /// Validates a live duct-sealing update without mutating any state and
    /// returns the resolved distribution it produces.
    pub(crate) fn prepare_duct_sealing_update(
        &self,
        update: DuctSealingUpdate,
    ) -> crate::Result<ResolvedDuctDistribution> {
        self.plan_duct_sealing_update(update)
            .map(|planned| planned.3)
            .map_err(|err| with_duct_context(err, &self.config.name))
    }

    /// Applies a live duct-sealing update atomically. Returns whether the
    /// distribution state changed; the owning equipment rebuilds its thermal
    /// and humidity port declarations with its own humidity-port policy.
    pub(crate) fn apply_duct_sealing_update(
        &mut self,
        update: DuctSealingUpdate,
    ) -> crate::Result<bool> {
        let (candidate, _inputs, state, readback) = self
            .plan_duct_sealing_update(update)
            .map_err(|err| with_duct_context(err, &self.config.name))?;
        if readback == self.duct_readback() {
            return Ok(false);
        }
        let served_zone = self.config.served_zone()?;
        self.duct_config = candidate;
        self.commit_duct_distribution_config();
        self.commit_duct_distribution_state(state);
        self.config.zone_heat_fractions = self.compute_zone_heat_fractions(served_zone);
        self.duct_modified = true;
        Ok(true)
    }

    /// Captures the postcard-safe duct-distribution checkpoint snapshot.
    #[must_use]
    pub(crate) fn duct_snapshot(&self) -> DuctDistributionSnapshot {
        DuctDistributionSnapshot::capture(self)
    }

    /// The duct snapshot to serialize into an equipment checkpoint, or `None`
    /// while the initialization-derived duct state is unmodified.
    #[must_use]
    pub(crate) fn duct_checkpoint_snapshot(&self) -> Option<DuctDistributionSnapshot> {
        self.duct_modified.then(|| self.duct_snapshot())
    }

    /// Validates the stored init-time duct snapshot for a checkpoint that
    /// omits an unmodified duct section.
    pub(crate) fn validate_initial_duct_snapshot(&self) -> crate::Result<ValidatedDuctSnapshot> {
        self.validate_duct_snapshot(self.duct_initial.clone())
    }

    /// Validates a decoded duct snapshot against this unit's resolved served
    /// zone and config name before any restore mutation.
    pub(crate) fn validate_duct_snapshot(
        &self,
        snapshot: DuctDistributionSnapshot,
    ) -> crate::Result<ValidatedDuctSnapshot> {
        if snapshot.sealing_supported != self.duct_sealing_supported {
            return Err(with_duct_context(
                HaresError::Equipment(format!(
                    "duct snapshot sealing support {} does not match the live equipment's {}",
                    snapshot.sealing_supported, self.duct_sealing_supported
                )),
                &self.config.name,
            ));
        }
        snapshot
            .into_validated(&self.config.name, self.config.zone_id)
            .map_err(|err| with_duct_context(err, &self.config.name))
    }

    /// Commits a validated duct snapshot infallibly and marks the duct state
    /// modified so later checkpoints persist it.
    pub(crate) fn commit_duct_snapshot(&mut self, validated: ValidatedDuctSnapshot) {
        self.commit_validated_duct_snapshot(validated);
        self.duct_modified = true;
    }

    /// Commits the validated init-time duct snapshot, clearing the modified
    /// marker so later checkpoints omit the redundant section again.
    pub(crate) fn commit_initial_duct_snapshot(&mut self, validated: ValidatedDuctSnapshot) {
        self.commit_validated_duct_snapshot(validated);
        self.duct_modified = false;
    }

    fn commit_validated_duct_snapshot(&mut self, validated: ValidatedDuctSnapshot) {
        self.duct_config = validated.config;
        self.duct_inputs = validated.inputs;
        self.duct_sealing_supported = validated.sealing_supported;
        self.duct_step_context_received = false;
        self.commit_duct_distribution_config();
        self.commit_duct_distribution_state(validated.distribution);
        self.config.zone_heat_fractions = self.compute_zone_heat_fractions(validated.served_zone);
    }

    /// Whether this unit uses the live coupled dynamic duct model.
    #[must_use]
    pub fn dynamic_ducts_active(&self) -> bool {
        matches!(
            self.duct_distribution,
            DuctDistributionState::Dynamic { .. }
        )
    }

    /// Clears the per-step duct context so a restored unit fails closed until
    /// the thermal solver pushes the next prepared or lightweight preview
    /// context.
    pub(crate) fn clear_duct_step_context(&mut self) {
        self.duct_step_context = DuctStepContext::default();
        self.duct_step_context_received = false;
    }

    /// Resolve the live dynamic duct model for this step, or the corrected
    /// static fallback when the prepared context has no mechanical-flow
    /// direction.
    pub(crate) fn resolve_dynamic_duct(
        &self,
        env: &hares_types::EnvironmentState,
    ) -> crate::Result<DynamicDuctResolution> {
        match &self.duct_distribution {
            DuctDistributionState::Dynamic { geometry, .. } => {
                self.resolve_dynamic_duct_at_capacity(env, geometry.reference_capacity_w())
            }
            _ => Err(HaresError::Equipment(
                "dynamic duct resolution requested for non-dynamic ducts".to_string(),
            )),
        }
    }

    /// Resolve the dynamic-duct base for the current step without choosing a
    /// stage airflow. The live model carries geometry and conditions; an
    /// unknown mechanical direction resolves to the corrected static fallback.
    pub(crate) fn resolve_dynamic_duct_base(
        &self,
        env: &hares_types::EnvironmentState,
    ) -> crate::Result<DynamicDuctBase> {
        let DuctDistributionState::Dynamic { geometry, fallback } = &self.duct_distribution else {
            return Err(HaresError::Equipment(
                "dynamic duct resolution requested for non-dynamic ducts".to_string(),
            ));
        };
        if !self.duct_step_context_received {
            return Err(HaresError::Physics(
                "missing DuctStepContext for dynamic duct evaluation".to_string(),
            ));
        }
        if !self.duct_step_context.has_known_direction() {
            if self.dynamic_duct_direction_warned.try_fire() {
                warn!(
                    equipment = %self.config.name,
                    served_zone = ?self.config.zone_id,
                    duct_zone = ?self.config.duct_zone_id,
                    "dynamic duct model requires a known mechanical ventilation direction; \
                     falling back to corrected static ASHRAE 152 duct distribution"
                );
            }
            let fallback = fallback.clone()?;
            return Ok(DynamicDuctBase::StaticFallback {
                served_fraction: fallback.served_fraction,
                duct_loss_fraction: fallback.duct_loss_fraction,
            });
        }
        let served_zone = self.config.zone_id.ok_or_else(|| {
            HaresError::Equipment("duct distribution: served zone not resolved".to_string())
        })?;
        let duct_zone = self.config.duct_zone_id.ok_or_else(|| {
            HaresError::Equipment(
                "dynamic duct distribution requires a modeled duct zone".to_string(),
            )
        })?;
        let conditions = duct_conditions_from_env(env, served_zone, duct_zone)?;
        Ok(DynamicDuctBase::Dynamic(DynamicDuctModel {
            geometry: *geometry,
            conditions,
            context: self.duct_step_context,
        }))
    }

    /// Resolve the live dynamic duct model for the selected stage capacity,
    /// preparing its geometry at the airflow that capacity drives.
    pub(crate) fn resolve_dynamic_duct_at_capacity(
        &self,
        env: &hares_types::EnvironmentState,
        stage_capacity_w: f64,
    ) -> crate::Result<DynamicDuctResolution> {
        match self.resolve_dynamic_duct_base(env)? {
            DynamicDuctBase::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            } => Ok(DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            }),
            DynamicDuctBase::Dynamic(model) => Ok(DynamicDuctResolution::Dynamic {
                stage: model.geometry.prepare_for_capacity(stage_capacity_w)?,
                conditions: model.conditions,
                context: model.context,
            }),
        }
    }

    /// Resolve the live dynamic duct model for an explicit stage airflow.
    pub(crate) fn resolve_dynamic_duct_at_flow(
        &self,
        env: &hares_types::EnvironmentState,
        airflow_m3_s: f64,
    ) -> crate::Result<DynamicDuctResolution> {
        match self.resolve_dynamic_duct_base(env)? {
            DynamicDuctBase::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            } => Ok(DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            }),
            DynamicDuctBase::Dynamic(model) => Ok(DynamicDuctResolution::Dynamic {
                stage: model.geometry.prepare_for_flow_m3_s(airflow_m3_s)?,
                conditions: model.conditions,
                context: model.context,
            }),
        }
    }

    /// Write the dynamic duct model's physical deliveries into the declared
    /// zones: net served delivery as `category`, and the pure duct-zone gain
    /// as `ThermalCategory::DuctLoss`.
    pub(crate) fn write_dynamic_duct_contributions(
        &self,
        ports: &mut PortSlots,
        delivery: &DynamicDuctDelivery,
        category: ThermalCategory,
    ) -> crate::Result<()> {
        if self.config.zone_heat_fractions.is_empty() {
            return Err(HaresError::Equipment(
                "write_zone_thermal_contributions called before update_zone_heat_fractions".into(),
            ));
        }
        let h_fg = hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;
        for &(zone, fraction) in &self.config.zone_heat_fractions {
            if fraction > 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: delivery.served_sensible_w * fraction,
                    radiant_gain_w: 0.0,
                    latent_gain_w: delivery.served_latent_w * fraction,
                    category,
                })?;
                if delivery.served_latent_w != 0.0 {
                    ports.accumulate(&PortContribution::Humidity {
                        zone,
                        moisture_mass_flow_kg_s: delivery.served_latent_w * fraction / h_fg,
                        paired_latent_gain_w: delivery.served_latent_w * fraction,
                    })?;
                }
            }
        }
        if let Some(duct_zone) = self.config.duct_zone_id
            && Some(duct_zone) != self.config.zone_id
        {
            ports.accumulate(&PortContribution::Thermal {
                zone: duct_zone,
                sensible_gain_w: delivery.duct_zone_sensible_w,
                radiant_gain_w: 0.0,
                latent_gain_w: delivery.duct_zone_latent_w,
                category: ThermalCategory::DuctLoss,
            })?;
            if delivery.duct_zone_latent_w != 0.0 {
                ports.accumulate(&PortContribution::Humidity {
                    zone: duct_zone,
                    moisture_mass_flow_kg_s: delivery.duct_zone_latent_w / h_fg,
                    paired_latent_gain_w: delivery.duct_zone_latent_w,
                })?;
            }
        }
        Ok(())
    }

    /// Effective duct distribution system efficiency (DSE) in `[0.0, 1.0]`.
    ///
    /// When `duct_zone_id` equals the served zone, duct losses stay inside the
    /// conditioned space and loop back to the served zone, so effective DSE is
    /// `1.0`. Otherwise returns the resolved served fraction.
    #[must_use]
    pub fn effective_duct_dse(&self) -> f64 {
        match &self.duct_distribution {
            DuctDistributionState::Static {
                served_fraction, ..
            } => *served_fraction,
            DuctDistributionState::Dynamic { .. } => 1.0,
            DuctDistributionState::Legacy => {
                match (self.config.zone_id, self.config.duct_zone_id) {
                    (Some(served), Some(duct)) if served == duct => 1.0,
                    _ => self.config.duct_dse.clamp(0.0, 1.0),
                }
            }
        }
    }

    /// Compute `zone_heat_fractions` from `duct_dse` and `duct_zone_id`.
    ///
    /// Fractions are absolute multipliers on pre-DSE capacity:
    ///   - conditioned zone: `effective_dse * (1 - basement_frac)`
    ///   - basement zone (if any): `effective_dse * basement_frac`
    ///   - duct zone (if any and different from conditioned): `1.0 - effective_dse`
    ///
    /// OCHRE HVAC.py lines 188-197.
    pub fn update_zone_heat_fractions(&mut self) -> crate::Result<()> {
        let served_zone = self.config.served_zone()?;
        // When ducts are located within the conditioned space, losses loop back to
        // the same zone (effectively DSE = 1.0). Route full served capacity there.
        if matches!(self.duct_distribution, DuctDistributionState::Legacy)
            && self.config.duct_zone_id == Some(served_zone)
            && self.config.duct_dse < 1.0
        {
            warn!(
                duct_dse = self.config.duct_dse,
                zone_id = %served_zone,
                "duct_zone == conditioned_zone with DSE < 1.0; \
                 treating as DSE=1.0 (losses stay in conditioned space)"
            );
        }
        self.config.zone_heat_fractions = self.compute_zone_heat_fractions(served_zone);
        Ok(())
    }

    /// Computes the deduplicated `(zone, fraction)` routing for a resolved
    /// served zone without mutating the equipment.
    fn compute_zone_heat_fractions(&self, served_zone: ZoneId) -> Vec<(ZoneId, f64)> {
        let served_basis = match &self.duct_distribution {
            // The legacy fraction list also carries its duct share, appended
            // below after the served and basement entries.
            DuctDistributionState::Legacy => self.effective_duct_dse(),
            DuctDistributionState::Static {
                served_fraction, ..
            } => *served_fraction,
            DuctDistributionState::Dynamic { .. } => 1.0,
        };
        let basement_frac = self.config.basement_heat_frac.clamp(0.0, 1.0);

        let conditioned_frac = served_basis * (1.0 - basement_frac);
        let mut fractions = vec![(served_zone, conditioned_frac)];

        if basement_frac > 0.0
            && let Some(basement_zone) = self.config.basement_zone_id
            && basement_zone != served_zone
        {
            fractions.push((basement_zone, served_basis * basement_frac));
        }

        if matches!(self.duct_distribution, DuctDistributionState::Legacy)
            && served_basis < 1.0
            && let Some(duct_zone) = self.config.duct_zone_id
            && duct_zone != served_zone
        {
            fractions.push((duct_zone, 1.0 - served_basis));
        }

        // Deduplicate zone entries when basement_zone == duct_zone: merge by
        // summing fractions so downstream code sees exactly one entry per zone.
        if fractions.len() <= 1 {
            return fractions;
        }
        let mut merged: Vec<(ZoneId, f64)> = Vec::with_capacity(fractions.len());
        for &(zone, frac) in &fractions {
            if let Some(entry) = merged.iter_mut().find(|(z, _)| *z == zone) {
                entry.1 += frac;
            } else {
                merged.push((zone, frac));
            }
        }
        merged
    }

    /// Whether the assembled routing delivers any of this unit's thermal
    /// output to its served zone. The interlock's ideal-delivery predicate
    /// reads this rather than mistaking a non-zero coil solve for indoor
    /// delivery when DSE or another zone split routes all of it elsewhere.
    ///
    /// A non-positive or non-finite effective DSE routes nothing into the
    /// served zone regardless of the cached heat fractions, so the gate reads
    /// DSE directly instead of trusting fractions that may have been computed
    /// before the DSE changed.
    pub(crate) fn has_served_zone_delivery(&self) -> bool {
        match &self.duct_distribution {
            DuctDistributionState::Dynamic { .. } => self
                .config
                .zone_heat_fractions
                .iter()
                .any(|&(zone, fraction)| Some(zone) == self.config.zone_id && fraction > 0.0),
            _ => {
                self.effective_duct_dse() > 0.0
                    && self.config.zone_id.is_some_and(|served| {
                        self.config
                            .zone_heat_fractions
                            .iter()
                            .any(|&(zone, fraction)| zone == served && fraction > 0.0)
                    })
            }
        }
    }

    /// Distribute pre-DSE capacity across zones using absolute `zone_heat_fractions`.
    ///
    /// Each fraction is a direct multiplier on `sensible_gain_w` / `latent_gain_w`.
    /// Callers must pass the served pre-DSE capacity after the bus availability
    /// scaling.
    pub fn write_zone_thermal_contributions(
        &self,
        ports: &mut PortSlots,
        sensible_gain_w: f64,
        latent_gain_w: f64,
        category: ThermalCategory,
    ) -> crate::Result<()> {
        if self.config.zone_heat_fractions.is_empty() {
            return Err(HaresError::Equipment(
                "write_zone_thermal_contributions called before update_zone_heat_fractions".into(),
            ));
        }

        let fractions: &[(ZoneId, f64)] = &self.config.zone_heat_fractions;

        let mut accumulate = |zone, fraction, effective_category| -> crate::Result<()> {
            if fraction > 0.0 {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: sensible_gain_w * fraction,
                    radiant_gain_w: 0.0,
                    latent_gain_w: latent_gain_w * fraction,
                    category: effective_category,
                })?;
            }
            Ok(())
        };
        for &(zone, fraction) in fractions {
            // A duct zone distinct from the served zone carries DuctLoss in the
            // legacy state. When it is also the basement zone, its merged
            // fraction includes post-DSE delivery, which must retain the
            // caller's category.
            if matches!(self.duct_distribution, DuctDistributionState::Legacy)
                && self.config.duct_zone_id.is_some_and(|dz| dz == zone)
                && Some(zone) != self.config.zone_id
            {
                let duct_fraction = 1.0 - self.effective_duct_dse();
                let delivered_fraction = fraction - duct_fraction;
                if delivered_fraction > 0.0 {
                    accumulate(zone, delivered_fraction, category)?;
                }
                accumulate(zone, duct_fraction, ThermalCategory::DuctLoss)?;
            } else {
                accumulate(zone, fraction, category)?;
            }
        }
        if let DuctDistributionState::Static {
            duct_loss_fraction, ..
        } = &self.duct_distribution
            && *duct_loss_fraction > 0.0
            && let Some(duct_zone) = self.config.duct_zone_id
            && Some(duct_zone) != self.config.zone_id
        {
            accumulate(duct_zone, *duct_loss_fraction, ThermalCategory::DuctLoss)?;
        }
        Ok(())
    }

    /// Apply effective duct distribution system efficiency (DSE) to a capacity value.
    pub fn apply_duct_dse(&self, capacity_w: f64) -> f64 {
        capacity_w * self.effective_duct_dse()
    }

    /// Invert [`Self::apply_duct_dse`]: recover the pre-DSE capacity that
    /// [`Self::write_zone_thermal_contributions`] must multiply by
    /// `effective_duct_dse()` to deliver `zone_load_w` to the served zone.
    ///
    /// Ideal-mode control solves for post-DSE served-zone sensible demand, so
    /// ducted equipment must invert that demand before sizing its coil, PLR,
    /// or backup stage. A unity DSE returns `zone_load_w` unchanged (0-ULP). A
    /// positive DSE below 1.0 divides, capping a division overflow (from a
    /// subnormal positive DSE) at `zone_load_w.signum() * f64::MAX`. A
    /// non-positive or non-finite DSE, or a non-finite `zone_load_w`, fails
    /// closed to `0.0` so an invalid routing never inflates a capacity command.
    #[must_use]
    #[inline]
    pub fn pre_dse_capacity_w(&self, zone_load_w: f64) -> f64 {
        if self.dynamic_ducts_active() {
            return if zone_load_w.is_finite() {
                zone_load_w
            } else {
                0.0
            };
        }
        let dse = self.effective_duct_dse();
        if dse <= 0.0 || !dse.is_finite() || !zone_load_w.is_finite() {
            return 0.0;
        }
        if dse >= 1.0 {
            return zone_load_w;
        }
        let gross_w = zone_load_w / dse;
        if gross_w.is_finite() {
            gross_w
        } else {
            zone_load_w.signum() * f64::MAX
        }
    }

    /// Rebuild thermal port declarations to include all zones referenced by
    /// `zone_heat_fractions`. Call after `update_zone_heat_fractions()` in init
    /// so that the port list matches the zones that will receive contributions.
    ///
    /// `needs_humidity` gates the `PortType::Humidity` declaration. Equipment
    /// passes `true` only when it writes `PortContribution::Humidity`, including
    /// dynamic ducted heating with served and duct-zone moisture transport.
    pub fn rebuild_thermal_ports(&self, ports: &mut Vec<PortDeclaration>, needs_humidity: bool) {
        use hares_types::PortType;
        ports.retain(|p| p.port_type != PortType::Thermal && p.port_type != PortType::Humidity);
        let add_zone = |zone: ZoneId, ports: &mut Vec<PortDeclaration>| {
            if !ports
                .iter()
                .any(|p| p.port_type == PortType::Thermal && p.zone == Some(zone))
            {
                ports.push(PortDeclaration::thermal(zone));
            }
            if needs_humidity
                && !ports
                    .iter()
                    .any(|p| p.port_type == PortType::Humidity && p.zone == Some(zone))
            {
                ports.push(PortDeclaration::humidity(zone));
            }
        };
        for &(zone, _) in &self.config.zone_heat_fractions {
            add_zone(zone, ports);
        }
        let include_duct_zone = match &self.duct_distribution {
            DuctDistributionState::Static {
                duct_loss_fraction, ..
            } => *duct_loss_fraction > 0.0,
            DuctDistributionState::Dynamic { .. } => true,
            DuctDistributionState::Legacy => false,
        };
        if include_duct_zone
            && let Some(duct_zone) = self.config.duct_zone_id
            && Some(duct_zone) != self.config.zone_id
        {
            add_zone(duct_zone, ports);
        }
    }
}

/// Asserts the ductless contract shared by HVAC equipment that models no
/// duct distribution: no live duct-sealing support, a `None` read-back, and
/// fail-closed validation/application.
#[cfg(test)]
pub(crate) fn assert_duct_sealing_unsupported(equipment: &mut dyn crate::Equipment, label: &str) {
    assert!(
        !equipment.supports_duct_sealing(),
        "{label}: a ductless unit must reject live duct sealing"
    );
    assert!(
        equipment.duct_distribution().is_none(),
        "{label}: a ductless unit has no duct distribution and must read back None"
    );
    let before = equipment
        .save_state()
        .expect("a ductless unit checkpoints before a rejected update");
    let update = DuctSealingUpdate {
        supply_leakage_frac: Some(0.05),
        ..DuctSealingUpdate::default()
    };
    let prepare_err = equipment
        .prepare_duct_sealing_update(update)
        .expect_err("a ductless unit rejects duct-sealing validation");
    assert!(
        prepare_err
            .to_string()
            .contains("no duct distribution to update"),
        "{label}: validation rejection names the missing duct distribution: {prepare_err}"
    );
    let apply_err = equipment
        .apply_duct_sealing(update)
        .expect_err("a ductless unit rejects duct-sealing application");
    assert!(
        apply_err
            .to_string()
            .contains("no duct distribution to update"),
        "{label}: application rejection names the missing duct distribution: {apply_err}"
    );
    assert!(
        equipment.duct_distribution().is_none(),
        "{label}: a rejected ductless update preserves the None read-back"
    );
    assert_eq!(
        equipment
            .save_state()
            .expect("a ductless unit checkpoints after a rejected update"),
        before,
        "{label}: a rejected update preserves the internal distribution used by physics and \
         checkpointing"
    );
}

/// Evaluate a prepared stage at an explicit part-load ratio with a model.
pub(crate) fn forward_dynamic_at_plr<M: DuctAirstreamModel>(
    stage: &PreparedDuctStage,
    conditions: &DuctConditions,
    context: &DuctStepContext,
    model: &M,
    plr: f64,
) -> crate::Result<DuctForwardResult> {
    let operation = DuctOperation {
        part_load_ratio: plr,
        runtime_fraction: model.runtime_fraction(plr),
        airstream_sensible_w: model.average_sensible_w(plr),
        airstream_latent_w: model.average_latent_w(plr),
        on_cycle_sensible_w: model.on_cycle_sensible_w(),
    };
    stage.forward(conditions, Some(context), &operation)
}

/// Locate interior stationary points of a smooth scalar response over
/// `[0, 1]` by scanning each analytic segment and bisecting derivative sign
/// changes. Scoped to the variable-speed bracket interpolators whose airflow
/// enters `exp(-UA / (m_on(f) * cp))` transcendentally; fixed-stage cycling
/// models resolve their critical points analytically through
/// `plf_sensible_critical_points` instead of sampling. Deterministic,
/// stack-only, and bounded by the caller's output capacity.
pub(crate) fn derivative_extrema<F>(
    evaluate: F,
    breakpoints: &[f64],
    out: &mut [f64],
) -> Result<usize, HaresError>
where
    F: Fn(f64) -> Result<f64, HaresError>,
{
    const ROOT_TOLERANCE: f64 = 1e-12;

    let mut bounds = [0.0_f64; 8];
    let mut bound_count = 2usize;
    bounds[0] = 0.0;
    bounds[1] = 1.0;
    for &point in breakpoints {
        if point.is_finite() && point > 0.0 && point < 1.0 && bound_count < bounds.len() {
            bounds[bound_count] = point;
            bound_count += 1;
        }
    }
    bounds[..bound_count].sort_unstable_by(f64::total_cmp);

    let derivative = |x: f64| -> Result<f64, HaresError> {
        let h = 1.0e-6_f64.min(0.25 * x.min(1.0 - x).max(1.0e-9));
        let lo = (x - h).max(0.0);
        let hi = (x + h).min(1.0);
        let span = hi - lo;
        if span <= 0.0 {
            Ok(0.0)
        } else {
            Ok((evaluate(hi)? - evaluate(lo)?) / span)
        }
    };

    let mut count = 0usize;
    for segment in bounds[..bound_count].windows(2) {
        let a = segment[0];
        let b = segment[1];
        if b - a <= ROOT_TOLERANCE {
            continue;
        }
        let samples = 8usize;
        let mut previous_x = a;
        let mut previous_d = derivative(previous_x)?;
        for j in 1..=samples {
            let x = a + (b - a) * j as f64 / samples as f64;
            let d = derivative(x)?;
            if (previous_d < 0.0 && d > 0.0) || (previous_d > 0.0 && d < 0.0) {
                let mut lo = previous_x;
                let mut hi = x;
                let mut d_lo = previous_d;
                for _ in 0..50 {
                    let mid = 0.5 * (lo + hi);
                    let d_mid = derivative(mid)?;
                    if (d_lo < 0.0 && d_mid > 0.0) || (d_lo > 0.0 && d_mid < 0.0) {
                        hi = mid;
                    } else {
                        lo = mid;
                        d_lo = d_mid;
                    }
                    if hi - lo <= 1.0e-12 {
                        break;
                    }
                }
                let root = 0.5 * (lo + hi);
                let duplicate = out[..count]
                    .iter()
                    .any(|&existing| (existing - root).abs() <= 1.0e-8);
                if root > 0.0 && root < 1.0 && !duplicate {
                    if count >= out.len() {
                        return Err(HaresError::Physics(
                            "duct model exceeded critical point buffer capacity".to_string(),
                        ));
                    }
                    out[count] = root;
                    count += 1;
                }
            }
            previous_x = x;
            previous_d = d;
        }
    }
    Ok(count)
}

/// Result of resolving a simple heating unit's dynamic duct step.
pub(crate) enum SimpleDynamicStep {
    Dynamic {
        plr: f64,
        delivery: DynamicDuctDelivery,
    },
    StaticFallback {
        served_fraction: f64,
    },
}

/// Resolve a simple heating unit's ideal request through an already-resolved
/// dynamic duct model. The caller resolves the duct model once per step so
/// the inverse and the committed delivery share the same stage and conditions.
pub(crate) fn resolve_simple_heating_dynamic(
    resolution: &DynamicDuctResolution,
    full_on_sensible_w: f64,
    requested_w: f64,
) -> crate::Result<SimpleDynamicStep> {
    match resolution {
        DynamicDuctResolution::StaticFallback {
            served_fraction, ..
        } => Ok(SimpleDynamicStep::StaticFallback {
            served_fraction: *served_fraction,
        }),
        DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } => {
            let model = LinearAirstreamModel {
                full_on_sensible_w,
                full_on_latent_w: 0.0,
            };
            if requested_w <= f64::EPSILON {
                return Ok(SimpleDynamicStep::Dynamic {
                    plr: 0.0,
                    delivery: DynamicDuctDelivery {
                        held_off: true,
                        ..DynamicDuctDelivery::default()
                    },
                });
            }
            let outcome = stage.invert_ideal(conditions, context, &model, requested_w, &[])?;
            if let Some(solution) = outcome.solution {
                let airstream_pre_w = model.average_sensible_w(solution.part_load_ratio);
                let delivery =
                    dynamic_delivery_from_forward(&solution.forward, airstream_pre_w, false);
                return Ok(SimpleDynamicStep::Dynamic {
                    plr: solution.part_load_ratio,
                    delivery,
                });
            }
            if outcome.best_delivery_w > 0.0
                && let Some(solution) = stage
                    .invert_ideal(conditions, context, &model, outcome.best_delivery_w, &[])?
                    .solution
                && solution.forward.served_sensible_w > 0.0
            {
                let airstream_pre_w = model.average_sensible_w(solution.part_load_ratio);
                let delivery =
                    dynamic_delivery_from_forward(&solution.forward, airstream_pre_w, false);
                return Ok(SimpleDynamicStep::Dynamic {
                    plr: solution.part_load_ratio,
                    delivery,
                });
            }
            let full_forward = forward_dynamic_at_plr(stage, conditions, context, &model, 1.0)?;
            let held_off = outcome.best_delivery_w <= 0.0 || full_forward.served_sensible_w <= 0.0;
            let plr = if held_off { 0.0 } else { 1.0 };
            let airstream_pre_w = if held_off {
                0.0
            } else {
                model.full_on_sensible_w
            };
            let delivery = if held_off {
                DynamicDuctDelivery {
                    held_off: true,
                    ..DynamicDuctDelivery::default()
                }
            } else {
                dynamic_delivery_from_forward(&full_forward, airstream_pre_w, false)
            };
            Ok(SimpleDynamicStep::Dynamic { plr, delivery })
        }
    }
}

/// Evaluate a simple heating request at the inverse's operating point using
/// the full-on heat that survives voltage and bus-availability response.
/// Returns `Ok(None)` when dynamic ducts are inactive.
pub(crate) fn simple_heating_dynamic_request_delivery(
    hvac: &HvacEquipment,
    env: &hares_types::EnvironmentState,
    inverse_full_on_sensible_w: f64,
    served_full_on_sensible_w: f64,
    requested_w: f64,
    availability_fraction: f64,
) -> crate::Result<Option<f64>> {
    if !hvac.dynamic_ducts_active() {
        return Ok(None);
    }
    let resolution = hvac.resolve_dynamic_duct(env)?;
    let step =
        resolve_simple_heating_dynamic(&resolution, inverse_full_on_sensible_w, requested_w)?;
    let served_full_on_sensible_w = served_full_on_sensible_w.max(0.0);
    match step {
        SimpleDynamicStep::Dynamic { plr, delivery } => {
            if delivery.held_off || plr <= 0.0 || served_full_on_sensible_w <= 0.0 {
                return Ok(Some(0.0));
            }
            match &resolution {
                DynamicDuctResolution::StaticFallback {
                    served_fraction, ..
                } => Ok(Some(served_full_on_sensible_w * plr * served_fraction)),
                resolution @ DynamicDuctResolution::Dynamic { .. } => {
                    let delivery = evaluate_dynamic_step_delivery(
                        resolution,
                        plr,
                        availability_fraction,
                        served_full_on_sensible_w * plr,
                        0.0,
                    )?;
                    Ok(Some(delivery.map_or(0.0, |delivery| {
                        if delivery.held_off {
                            0.0
                        } else {
                            delivery.served_sensible_w
                        }
                    })))
                }
            }
        }
        SimpleDynamicStep::StaticFallback { served_fraction } => {
            let duty = if served_fraction > 0.0 && inverse_full_on_sensible_w > 0.0 {
                (requested_w / served_fraction / inverse_full_on_sensible_w).clamp(0.0, 1.0)
            } else {
                0.0
            };
            Ok(Some(served_full_on_sensible_w * duty * served_fraction))
        }
    }
}

fn duct_conditions_from_env(
    env: &hares_types::EnvironmentState,
    served_zone: ZoneId,
    duct_zone: ZoneId,
) -> crate::Result<DuctConditions> {
    let served = env
        .zones
        .iter()
        .find(|zone| zone.id == served_zone)
        .ok_or_else(|| HaresError::Equipment(format!("zone {served_zone:?} not found")))?;
    let duct = env
        .zones
        .iter()
        .find(|zone| zone.id == duct_zone)
        .ok_or_else(|| HaresError::Equipment(format!("zone {duct_zone:?} not found")))?;
    let outdoor_temp_c = env.weather.outdoor_temp_c;
    let outdoor_humidity_ratio = env.weather.outdoor_humidity_ratio;
    let outdoor_air_density_kg_m3 = hares_physics::air_properties::moist_air_density_kg_m3(
        env.weather.pressure_pa(),
        outdoor_temp_c,
        outdoor_humidity_ratio,
    );
    Ok(DuctConditions {
        zone_temp_c: served.temperature_c,
        zone_humidity_ratio: served.humidity_ratio,
        duct_zone_temp_c: duct.temperature_c,
        duct_zone_humidity_ratio: duct.humidity_ratio,
        outdoor_temp_c,
        outdoor_humidity_ratio,
        outdoor_air_density_kg_m3,
    })
}

/// Whether a dynamic-heating forward result has no net heating delivery: the
/// airstream serves no sensible heat, or the latent moisture exchange removes
/// at least as much energy as the sensible delivery adds. A heating unit must
/// hold such a step off rather than publish a negative heating output.
pub(crate) fn dynamic_heating_delivery_holds_off(
    served_sensible_w: f64,
    served_latent_w: f64,
) -> bool {
    served_sensible_w <= 0.0 || served_sensible_w + served_latent_w <= 0.0
}

/// Whether a dynamic-cooling forward result has no net cooling delivery: the
/// airstream serves no sensible cooling, or latent moisture gain adds at least
/// as much energy as the sensible cooling removes. A cooling unit must hold
/// such a step off rather than publish a non-cooling output.
pub(crate) fn dynamic_cooling_delivery_holds_off(
    served_sensible_w: f64,
    served_latent_w: f64,
) -> bool {
    served_sensible_w >= 0.0 || served_sensible_w + served_latent_w >= 0.0
}

/// Evaluate the dynamic stage for a step's final committed airstream output
/// (after voltage, availability, and curtailment response). Average heat is
/// already availability-scaled; on-cycle heat is recovered by removing that
/// factor while duct runtime carries it, so leakage infiltration runs only
/// during the energized fraction.
pub(crate) fn evaluate_dynamic_step_delivery(
    resolution: &DynamicDuctResolution,
    plr: f64,
    availability_fraction: f64,
    airstream_sensible_w: f64,
    airstream_latent_w: f64,
) -> crate::Result<Option<DynamicDuctDelivery>> {
    let DynamicDuctResolution::Dynamic {
        stage,
        conditions,
        context,
    } = resolution
    else {
        return Ok(None);
    };
    let energized_plr = plr * availability_fraction;
    let full_on_sensible_w = if energized_plr > 0.0 {
        airstream_sensible_w / energized_plr
    } else {
        0.0
    };
    let operation = DuctOperation {
        part_load_ratio: plr,
        runtime_fraction: energized_plr.clamp(0.0, 1.0),
        airstream_sensible_w,
        airstream_latent_w,
        on_cycle_sensible_w: full_on_sensible_w,
    };
    let forward = stage.forward(conditions, Some(context), &operation)?;
    let held_off = energized_plr <= 0.0
        || (airstream_sensible_w > 0.0
            && dynamic_heating_delivery_holds_off(
                forward.served_sensible_w,
                forward.served_latent_w,
            ));
    let delivery = if held_off {
        DynamicDuctDelivery {
            held_off: true,
            ..DynamicDuctDelivery::default()
        }
    } else {
        dynamic_delivery_from_forward(&forward, airstream_sensible_w, false)
    };
    Ok(Some(delivery))
}

/// Build the heating delivery summary from a dynamic forward result.
///
/// Every caller is a heating stage (furnace, heat-pump heater, or simple
/// heating unit), so the duct-loss telemetry uses the heating direction.
pub(crate) fn dynamic_delivery_from_forward(
    forward: &DuctForwardResult,
    airstream_pre_w: f64,
    held_off: bool,
) -> DynamicDuctDelivery {
    DynamicDuctDelivery {
        served_sensible_w: forward.served_sensible_w,
        served_latent_w: forward.served_latent_w,
        duct_zone_sensible_w: forward.duct_zone_sensible_w,
        duct_zone_latent_w: forward.duct_zone_latent_w,
        infiltration_sensible_w: forward.infiltration_sensible_w,
        duct_loss_w: directional_duct_loss_w(
            airstream_pre_w - forward.served_sensible_w - forward.served_latent_w,
        ),
        held_off,
    }
}

#[cfg(test)]
mod tests {
    use hares_types::ZoneId;

    use super::super::hvac_core::{HvacEquipment, HvacEquipmentType};

    fn make_hvac() -> HvacEquipment {
        HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1))
    }

    #[test]
    fn directional_duct_loss_preserves_non_finite_values_and_clamps_finite_net_gains() {
        assert!(super::directional_duct_loss_w(f64::NAN).is_nan());
        assert_eq!(super::directional_duct_loss_w(f64::INFINITY), f64::INFINITY);
        assert_eq!(
            super::directional_duct_loss_w(f64::NEG_INFINITY),
            f64::NEG_INFINITY
        );
        assert_eq!(super::directional_duct_loss_w(-25.0), 0.0);
        assert_eq!(super::directional_duct_loss_w(25.0), 25.0);
    }

    #[test]
    fn warm_duct_zone_heating_reports_zero_directional_duct_loss() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        hvac.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.02,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        });
        let mut env = env_with_zones();
        env.zones
            .iter_mut()
            .find(|zone| zone.id == ZoneId(2))
            .expect("the duct zone exists")
            .temperature_c = 60.0;
        let resolution = hvac.resolve_dynamic_duct(&env).unwrap();
        let step = super::resolve_simple_heating_dynamic(&resolution, 5_000.0, 2_000.0).unwrap();
        let super::SimpleDynamicStep::Dynamic { delivery, .. } = step else {
            panic!("the complete geometry must resolve dynamically");
        };
        assert!(
            delivery.duct_zone_sensible_w < 0.0,
            "the warm duct zone must physically lose heat to the heating airstream, got {} W",
            delivery.duct_zone_sensible_w
        );
        assert_eq!(
            delivery.duct_loss_w, 0.0,
            "HVAC Duct Losses is a nonnegative loss magnitude: a net duct-zone heat gain reports zero"
        );
    }

    /// DSE is a direct capacity multiplier: 10000 * 0.80 = 8000 W.
    #[test]
    fn duct_dse_scales_capacity() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.80;
        let result = hvac.apply_duct_dse(10_000.0);
        assert!(
            (result - 8_000.0).abs() < 1e-9,
            "expected 8000 W, got {result}"
        );
    }

    /// DSE = 1.0, no basement, no duct zone: conditioned zone gets 100%.
    #[test]
    fn zone_heat_fractions_single_zone_no_duct_loss() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.config.basement_heat_frac = 0.0;
        hvac.config.duct_zone_id = None;
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(hvac.config.zone_heat_fractions.len(), 1);
        let (zone, frac) = hvac.config.zone_heat_fractions[0];
        assert_eq!(zone, ZoneId(1));
        assert!(
            (frac - 1.0).abs() < 1e-12,
            "conditioned zone fraction must be 1.0, got {frac}"
        );
    }

    /// DSE = 0.85, basement_heat_frac = 0.30, with basement and duct zones.
    /// conditioned: 0.85 * (1 - 0.30) = 0.595
    /// basement:    0.85 * 0.30 = 0.255
    /// duct:        1.0 - 0.85 = 0.15
    #[test]
    fn zone_heat_fractions_with_basement() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.30;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(hvac.config.zone_heat_fractions.len(), 3);

        let cond = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(1))
            .unwrap()
            .1;
        let bsmt = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(2))
            .unwrap()
            .1;
        let duct = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(3))
            .unwrap()
            .1;

        assert!(
            (cond - 0.595).abs() < 1e-9,
            "conditioned fraction: expected 0.595, got {cond}"
        );
        assert!(
            (bsmt - 0.255).abs() < 1e-9,
            "basement fraction: expected 0.255, got {bsmt}"
        );
        assert!(
            (duct - 0.15).abs() < 1e-9,
            "duct fraction: expected 0.15, got {duct}"
        );

        let total = cond + bsmt + duct;
        assert!(
            (total - 1.0).abs() < 1e-9,
            "fractions must sum to 1.0, got {total}"
        );
    }

    /// DSE = 1.0 means no duct losses, so no duct zone entry should appear.
    #[test]
    fn duct_dse_one_no_duct_zone_entry() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let has_duct = hvac
            .config
            .zone_heat_fractions
            .iter()
            .any(|&(z, _)| z == ZoneId(3));
        assert!(
            !has_duct,
            "DSE=1.0 must not produce a duct zone entry, got {:?}",
            hvac.config.zone_heat_fractions
        );
    }

    /// When duct_zone_id == zone_id (ducts are within the conditioned space), no heat
    /// is lost externally -- the conditioned zone must receive the full gross capacity.
    #[test]
    fn update_zone_heat_fractions_same_duct_zone() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.0;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            1,
            "duct_zone == indoor_zone must produce exactly one zone entry; \
             got {:?}",
            hvac.config.zone_heat_fractions
        );
        let (zone, frac) = hvac.config.zone_heat_fractions[0];
        assert_eq!(zone, ZoneId(1));
        assert!(
            (frac - 1.0).abs() < 1e-9,
            "conditioned fraction must be 1.0 when ducts are within the conditioned space, got {frac}"
        );
    }

    /// `effective_duct_dse` and `apply_duct_dse` return unity when ducts sit in
    /// the served zone and otherwise return `duct_dse.clamp(0.0, 1.0)`.
    #[test]
    fn effective_duct_dse_returns_one_for_same_zone_and_clamps_otherwise() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.80;

        hvac.config.duct_zone_id = None;
        assert!((hvac.effective_duct_dse() - 0.80).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 8_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = Some(ZoneId(3));
        assert!((hvac.effective_duct_dse() - 0.80).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 8_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = Some(ZoneId(1));
        assert!((hvac.effective_duct_dse() - 1.0).abs() < 1e-12);
        assert!((hvac.apply_duct_dse(10_000.0) - 10_000.0).abs() < 1e-9);

        hvac.config.duct_zone_id = None;
        hvac.config.duct_dse = 1.25;
        assert!((hvac.effective_duct_dse() - 1.0).abs() < 1e-12);
        hvac.config.duct_dse = -0.10;
        assert!(hvac.effective_duct_dse().abs() < 1e-12);
    }

    /// `pre_dse_capacity_w` inverts `apply_duct_dse`: the pre-DSE capacity it
    /// returns lands back on the requested post-DSE load after the served-zone
    /// fraction is applied.
    #[test]
    fn pre_dse_capacity_w_inverts_apply_duct_dse() {
        let mut hvac = make_hvac();

        // A power-of-two DSE inverts bit-identically.
        hvac.config.duct_dse = 0.5;
        let pre = hvac.pre_dse_capacity_w(4_000.0);
        assert_eq!(pre.to_bits(), 8_000.0f64.to_bits());
        assert_eq!(hvac.apply_duct_dse(pre).to_bits(), 4_000.0f64.to_bits());

        // A non-power-of-two DSE inverts to the pre-DSE capacity the served
        // zone needs.
        hvac.config.duct_dse = 0.80;
        let pre = hvac.pre_dse_capacity_w(4_000.0);
        assert!(
            (pre - 5_000.0).abs() < 1e-9,
            "expected 5000 W pre-DSE, got {pre}"
        );
        assert!((hvac.apply_duct_dse(pre) - 4_000.0).abs() < 1e-9);
    }

    /// A unity or better DSE leaves the load unchanged bit-for-bit, including
    /// the same-zone duct shortcut that forces DSE to 1.0.
    #[test]
    fn pre_dse_capacity_w_is_bit_identical_at_unity_dse() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        for load in [0.0, 4_000.0, 12_345.678, -9_000.0] {
            assert_eq!(
                hvac.pre_dse_capacity_w(load).to_bits(),
                load.to_bits(),
                "unity DSE must return {load} unchanged"
            );
        }

        // Clamping above unity preserves the same bit identity.
        hvac.config.duct_dse = 1.25;
        let load = 12_345.678;
        assert_eq!(hvac.pre_dse_capacity_w(load).to_bits(), load.to_bits());

        // Ducts in the served zone are unity DSE even with a configured DSE
        // below 1.0.
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        for load in [0.0, 4_000.0, -9_000.0] {
            assert_eq!(hvac.pre_dse_capacity_w(load).to_bits(), load.to_bits());
        }
    }

    /// Zero, non-finite DSE, and non-finite loads fail closed to zero rather
    /// than inflating a capacity command.
    #[test]
    fn pre_dse_capacity_w_fails_closed_for_invalid_inputs() {
        let mut hvac = make_hvac();

        hvac.config.duct_dse = 0.0;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        hvac.config.duct_dse = -0.2;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        hvac.config.duct_dse = f64::NAN;
        assert_eq!(hvac.pre_dse_capacity_w(4_000.0), 0.0);

        for dse in [0.8, 1.0] {
            hvac.config.duct_dse = dse;
            for load in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_eq!(hvac.pre_dse_capacity_w(load), 0.0, "dse={dse}, load={load}");
            }
        }
    }

    /// A subnormal positive DSE drives the division to infinity; the helper
    /// caps the result at the load's sign times `f64::MAX` instead.
    #[test]
    fn pre_dse_capacity_w_caps_subnormal_division_overflow() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = f64::from_bits(1);

        assert_eq!(hvac.pre_dse_capacity_w(1.0), f64::MAX);
        assert_eq!(hvac.pre_dse_capacity_w(-1.0), -f64::MAX);
    }

    /// The delivery gate fails closed whenever the effective DSE is not
    /// positive, even if cached heat fractions still show served-zone delivery.
    #[test]
    fn has_served_zone_delivery_requires_positive_effective_dse() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();
        assert!(hvac.has_served_zone_delivery());

        // Mutating DSE after the fractions were cached must still fail closed.
        hvac.config.duct_dse = 0.0;
        assert!(!hvac.has_served_zone_delivery());

        hvac.config.duct_dse = -0.2;
        assert!(!hvac.has_served_zone_delivery());

        hvac.config.duct_dse = f64::NAN;
        assert!(!hvac.has_served_zone_delivery());

        // The same-zone duct shortcut restores unity DSE delivery.
        hvac.config.duct_dse = 0.0;
        hvac.config.duct_zone_id = Some(ZoneId(1));
        assert!(hvac.has_served_zone_delivery());
    }

    /// write_zone_thermal_contributions with a positive sensible gain (heating).
    /// DSE=1.0, single zone → conditioned zone must receive the full gain.
    #[test]
    fn write_zone_thermal_contributions_heating() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let sensible_w = 8_000.0_f64;
        let latent_w = 0.0_f64;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            sensible_w,
            latent_w,
            ThermalCategory::HvacHeating,
        )
        .expect("write must succeed for declared zone");

        let acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (acc.sensible_gain_w - sensible_w).abs() < 1e-9,
            "zone 1 sensible gain: expected {sensible_w} W, got {}",
            acc.sensible_gain_w
        );
        assert!(
            acc.latent_gain_w.abs() < 1e-9,
            "zone 1 latent gain must be zero, got {}",
            acc.latent_gain_w
        );
    }

    /// write_zone_thermal_contributions with a negative sensible gain (cooling).
    /// The sign must pass through unchanged -- cooling is a negative heat contribution.
    #[test]
    fn write_zone_thermal_contributions_cooling() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let sensible_w = -9_000.0_f64; // negative = cooling load removed
        let latent_w = -1_500.0_f64;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            sensible_w,
            latent_w,
            ThermalCategory::HvacCooling,
        )
        .expect("write must succeed for declared zone");

        let acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (acc.sensible_gain_w - sensible_w).abs() < 1e-9,
            "cooling sensible must be negative: expected {sensible_w} W, got {}",
            acc.sensible_gain_w
        );
        assert!(
            acc.sensible_gain_w < 0.0,
            "cooling sensible gain must be negative, got {}",
            acc.sensible_gain_w
        );
        assert!(
            (acc.latent_gain_w - latent_w).abs() < 1e-9,
            "cooling latent: expected {latent_w} W, got {}",
            acc.latent_gain_w
        );
    }

    /// DSE=0.7, duct zone receives DuctLoss category.
    #[test]
    fn duct_zone_tagged_duct_loss() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        let duct_acc = ports.thermal.iter().find(|a| a.zone == ZoneId(2)).unwrap();
        assert!(
            (duct_acc.sensible_for_category(ThermalCategory::DuctLoss) - 3_000.0).abs() < 1e-9,
            "duct zone must receive 3_000 W as DuctLoss"
        );
        assert!(
            duct_acc
                .sensible_for_category(ThermalCategory::HvacHeating)
                .abs()
                < 1e-12,
            "duct zone must NOT have HvacHeating"
        );
    }

    /// Conditioned zone keeps the caller's category (HvacHeating), not DuctLoss.
    #[test]
    fn conditioned_zone_not_tagged_duct_loss() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        let cond_acc = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (cond_acc.sensible_for_category(ThermalCategory::HvacHeating) - 7_000.0).abs() < 1e-9,
            "conditioned zone must receive 7_000 W as HvacHeating"
        );
        assert!(
            cond_acc
                .sensible_for_category(ThermalCategory::DuctLoss)
                .abs()
                < 1e-12,
            "conditioned zone must NOT have DuctLoss"
        );
    }

    /// When basement_zone == duct_zone, deduplication merges into a single entry.
    #[test]
    fn basement_equals_duct_zone_merges() {
        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.basement_heat_frac = 0.2;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(2)); // same as basement
        hvac.update_zone_heat_fractions().unwrap();

        // conditioned: 0.8 * 0.8 = 0.64
        // basement:    0.8 * 0.2 = 0.16
        // duct:        0.2
        // merged zone 2: 0.16 + 0.2 = 0.36
        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            2,
            "basement==duct must produce 2 entries (not 3); got {:?}",
            hvac.config.zone_heat_fractions
        );
        let merged_frac = hvac
            .config
            .zone_heat_fractions
            .iter()
            .find(|&&(z, _)| z == ZoneId(2))
            .unwrap()
            .1;
        assert!(
            (merged_frac - 0.36).abs() < 1e-9,
            "merged zone 2 fraction must be 0.36, got {merged_frac}"
        );
        let total: f64 = hvac.config.zone_heat_fractions.iter().map(|(_, f)| f).sum();
        assert!(
            (total - 1.0).abs() < 1e-9,
            "fractions must sum to 1.0, got {total}"
        );
    }

    /// When basement_zone == duct_zone, the merged entry receives the correct
    /// total watts without confusing delivered basement heat with duct loss.
    #[test]
    fn basement_equals_duct_zone_write_zone_contributions() {
        use hares_types::{PortSlots, ThermalAccumulator, ThermalCategory};

        let mut hvac = make_hvac(); // conditioned = ZoneId(1)
        hvac.config.duct_dse = 0.8;
        hvac.config.basement_heat_frac = 0.2;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(2)); // same as basement
        hvac.update_zone_heat_fractions().unwrap();

        // conditioned: 0.8 * 0.8 = 0.64
        // merged zone 2: basement delivery (0.8*0.2=0.16) + duct loss (0.2).
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };

        let gross_w = 10_000.0;
        hvac.write_zone_thermal_contributions(
            &mut ports,
            gross_w,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write must succeed");

        // Conditioned zone: 10000 * 0.64 = 6400 W as HvacHeating
        let cond = ports.thermal.iter().find(|a| a.zone == ZoneId(1)).unwrap();
        assert!(
            (cond.sensible_for_category(ThermalCategory::HvacHeating) - 6_400.0).abs() < 1e-9,
            "conditioned zone must receive 6400 W HvacHeating, got {}",
            cond.sensible_for_category(ThermalCategory::HvacHeating)
        );

        // Only the 2000 W duct-loss share is DuctLoss. The 1600 W post-DSE
        // basement delivery remains HvacHeating even though both shares occupy
        // one merged zone-fraction entry.
        let merged = ports.thermal.iter().find(|a| a.zone == ZoneId(2)).unwrap();
        assert!(
            (merged.sensible_for_category(ThermalCategory::DuctLoss) - 2_000.0).abs() < 1e-9,
            "merged zone 2 must receive 2000 W as DuctLoss, got {}",
            merged.sensible_for_category(ThermalCategory::DuctLoss)
        );
        assert!(
            (merged.sensible_for_category(ThermalCategory::HvacHeating) - 1_600.0).abs() < 1e-9,
            "merged zone 2 must retain 1600 W as HvacHeating, got {}",
            merged.sensible_for_category(ThermalCategory::HvacHeating)
        );

        // Total watts are physically correct: 6400 + 3600 = 10000
        let total = cond.sensible_gain_w + merged.sensible_gain_w;
        assert!(
            (total - gross_w).abs() < 1e-9,
            "total watts must equal gross capacity {gross_w}, got {total}"
        );
    }

    /// Cooling system with finished basement: basement_heat_frac should be 0.0
    /// (cooling doesn't route to basement). Verify no basement zone entry.
    #[test]
    fn cooling_finished_basement_no_basement_frac() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.duct_dse = 0.85;
        hvac.config.basement_heat_frac = 0.0; // cooling systems don't route to basement
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let has_basement = hvac
            .config
            .zone_heat_fractions
            .iter()
            .any(|&(z, _)| z == ZoneId(2));
        assert!(
            !has_basement,
            "cooling with basement_heat_frac=0 must not route to basement; got {:?}",
            hvac.config.zone_heat_fractions
        );
        assert_eq!(
            hvac.config.zone_heat_fractions.len(),
            2,
            "expected conditioned + duct zones only; got {:?}",
            hvac.config.zone_heat_fractions
        );
    }

    /// After update_zone_heat_fractions with duct zone, rebuild_thermal_ports
    /// must include the duct zone in port declarations.
    #[test]
    fn port_declaration_includes_duct_zone_after_init() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, true);

        // Should have electrical + thermal(1) + thermal(3)
        let thermal_ports: Vec<_> = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .collect();
        assert_eq!(
            thermal_ports.len(),
            2,
            "must have thermal ports for conditioned + duct zone; got {:?}",
            thermal_ports
        );
        assert!(
            thermal_ports.iter().any(|p| p.zone == Some(ZoneId(1))),
            "conditioned zone thermal port missing"
        );
        assert!(
            thermal_ports.iter().any(|p| p.zone == Some(ZoneId(3))),
            "duct zone thermal port missing"
        );
        // Non-thermal ports must be preserved.
        assert!(
            ports.iter().any(|p| p.port_type == PortType::Electrical),
            "electrical port must be preserved after rebuild"
        );
    }

    /// rebuild_thermal_ports with needs_humidity=false must produce only
    /// Thermal declarations — no Humidity entries.
    #[test]
    fn rebuild_thermal_ports_without_humidity_omits_humidity_declarations() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 1.0;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, false);

        let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
        assert!(
            !has_humidity,
            "needs_humidity=false must not produce Humidity declarations; got {:?}",
            ports
        );

        let thermal_count = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .count();
        assert_eq!(
            thermal_count, 1,
            "must retain exactly one Thermal declaration for the conditioned zone"
        );
    }

    /// rebuild_thermal_ports with needs_humidity=true must include Humidity
    /// declarations alongside Thermal for every zone_heat_fractions entry.
    #[test]
    fn rebuild_thermal_ports_with_humidity_includes_humidity_declarations() {
        use hares_types::{PortDeclaration, PortType};

        let mut hvac = make_hvac();
        hvac.config.duct_dse = 0.85;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        hvac.rebuild_thermal_ports(&mut ports, true);

        let humidity_zones: Vec<_> = ports
            .iter()
            .filter(|p| p.port_type == PortType::Humidity)
            .map(|p| p.zone)
            .collect();
        assert_eq!(
            humidity_zones.len(),
            2,
            "must have Humidity for conditioned + duct zone; got {:?}",
            humidity_zones
        );
        assert!(
            humidity_zones.contains(&Some(ZoneId(1))),
            "conditioned zone humidity port missing"
        );
        assert!(
            humidity_zones.contains(&Some(ZoneId(3))),
            "duct zone humidity port missing"
        );

        let thermal_count = ports
            .iter()
            .filter(|p| p.port_type == PortType::Thermal)
            .count();
        assert_eq!(
            thermal_count, 2,
            "must have Thermal for both zones alongside Humidity"
        );
    }

    /// Regression test: every HvacEquipmentType that is known to write
    /// PortContribution::Humidity passes needs_humidity=true (and therefore
    /// produces Humidity port declarations). Every type that does not write
    /// Humidity passes false and produces no Humidity declarations.
    #[test]
    fn hvac_equipment_types_declare_humidity_only_when_writing_it() {
        use hares_types::{PortDeclaration, PortType};

        use super::super::hvac_core::HvacEquipmentType;

        // Equipment types that write PortContribution::Humidity (air conditioners
        // and heat pump coolers). All other HVAC equipment is heating-only and
        // does not write humidity.
        let humidity_writers: &[HvacEquipmentType] = &[
            HvacEquipmentType::AcCooler,
            HvacEquipmentType::AshpHeatPumpCooling,
            HvacEquipmentType::MiniSplitCool,
            HvacEquipmentType::GshpHeatPumpCooling,
            HvacEquipmentType::WshpHeatPumpCooling,
        ];

        // Non-dynamic heating paths that call rebuild_thermal_ports (via furnace,
        // boiler, or heat pump heater init) do not write humidity. Dynamic
        // heating humidity wiring is covered by the equipment init tests.
        let non_writers: &[HvacEquipmentType] = &[
            HvacEquipmentType::GasFurnace,
            HvacEquipmentType::ElectricFurnace,
            HvacEquipmentType::AshpHeatPumpOnly,
            HvacEquipmentType::AshpHeatPumpAux,
            HvacEquipmentType::MiniSplitHeat,
            HvacEquipmentType::GshpHeatPumpHeating,
            HvacEquipmentType::WshpHeatPumpHeating,
            HvacEquipmentType::Baseboard,
            HvacEquipmentType::Boiler,
            HvacEquipmentType::Other,
        ];

        for &eq_type in humidity_writers {
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            hvac.config.zone_heat_fractions = vec![(ZoneId(1), 1.0)];
            let mut ports = vec![PortDeclaration::thermal(ZoneId(1))];
            hvac.rebuild_thermal_ports(&mut ports, true);

            let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
            assert!(
                has_humidity,
                "{eq_type:?} writes Humidity but humidity port declaration missing"
            );
        }

        for &eq_type in non_writers {
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            hvac.config.zone_heat_fractions = vec![(ZoneId(1), 1.0)];
            let mut ports = vec![PortDeclaration::thermal(ZoneId(1))];
            hvac.rebuild_thermal_ports(&mut ports, false);

            let has_humidity = ports.iter().any(|p| p.port_type == PortType::Humidity);
            assert!(
                !has_humidity,
                "{eq_type:?} does not write Humidity but humidity port declaration present"
            );
        }
    }
    use super::super::core_config::DuctConfig;
    use super::{
        DuctDistributionInputs, DuctDistributionState, DuctDistributionStateSnapshot,
        DuctFallbackSnapshot, DuctSeason, DynamicDuctResolution, StaticSplitSnapshot,
        calculate_duct_distribution, parse_ashrae152_zone_type,
    };
    use chrono::TimeZone;
    use hares_physics::ashrae152::{DuctDseInput, ThermalRegainPolicy};
    use hares_types::{
        EnvironmentState, PortDeclaration, PortSlots, PortType, ThermalAccumulator,
        ThermalCategory, ZoneState,
    };

    fn distribution_inputs(capacity_w: f64, fan_flow_m3_s: f64) -> DuctDistributionInputs {
        DuctDistributionInputs {
            season: DuctSeason::Heating,
            capacity_w,
            fan_flow_m3_s,
            n_speeds: 1,
            capacity_low_w: None,
            fan_flow_low_m3_s: None,
            is_heat_pump: false,
        }
    }

    fn env_with_zones() -> EnvironmentState {
        let mut env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: Vec::new(),
            weather: hares_types::WeatherState::default(),
            grid: hares_types::GridState::default(),
            domains: hares_types::DomainSlots::default(),
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .unwrap(),
            dst_offset_secs: 0,
            time_res: chrono::Duration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        env.zones = vec![
            ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            },
            ZoneState {
                id: ZoneId(2),
                temperature_c: 5.0,
                humidity_ratio: 0.004,
                volume_m3: 80.0,
            },
        ];
        env.weather.outdoor_temp_c = -5.0;
        env.weather.outdoor_humidity_ratio = 0.002;
        env
    }

    fn complete_duct_config(duct_zone_id: Option<u16>) -> DuctConfig {
        DuctConfig {
            duct_zone_id,
            duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
            duct_house_volume_m3: Some(500.0),
            duct_supply_leakage_frac: Some(0.05),
            duct_return_leakage_frac: Some(0.03),
            duct_supply_ua_w_k: Some(20.0),
            duct_return_ua_w_k: Some(10.0),
            duct_supply_area_m2: Some(20.0),
            duct_return_area_m2: Some(10.0),
            duct_supply_r_m2_k_w: Some(1.0),
            duct_return_r_m2_k_w: Some(1.0),
            ..DuctConfig::default()
        }
    }

    fn static_duct_config(duct_zone_id: Option<u16>) -> DuctConfig {
        DuctConfig {
            duct_zone_id,
            duct_zone_type: Some("attic_vented".to_string()),
            duct_house_volume_m3: Some(340.0),
            duct_supply_leakage_frac: Some(0.10),
            duct_return_leakage_frac: Some(0.06),
            duct_supply_area_m2: Some(9.29),
            duct_return_area_m2: Some(4.65),
            duct_supply_r_m2_k_w: Some(1.76),
            duct_return_r_m2_k_w: Some(1.76),
            ..DuctConfig::default()
        }
    }

    #[test]
    fn derivative_extrema_finds_a_narrow_extremum_next_to_an_endpoint() {
        let breakpoints = [0.0, 1.0];
        let mut out = [0.0; 4];
        let count =
            super::derivative_extrema(|x| Ok((x - 0.9) * (x - 1.0)), &breakpoints, &mut out)
                .unwrap();
        assert!(
            out[..count].iter().any(|x| (x - 0.95).abs() < 1e-6),
            "the extremum at 0.95 must not escape between the last interior sample and the endpoint: {out:?}"
        );
    }

    #[test]
    fn tier1_explicit_dse_discards_losses_outdoors_for_some_and_none_duct_zone() {
        for duct_zone_id in [Some(2), None] {
            let mut hvac = make_hvac();
            let mut duct = DuctConfig {
                dse_heat: Some(0.8),
                duct_zone_id,
                ..DuctConfig::default()
            };
            if duct_zone_id.is_some() {
                duct.duct_zone_type = Some("attic_vented".to_string());
            }
            hvac.init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.47))
                .unwrap();
            assert_eq!(hvac.config.duct_dse, 0.8);
            assert!(matches!(
                hvac.duct_distribution,
                DuctDistributionState::Static {
                    served_fraction,
                    duct_loss_fraction: 0.0,
                } if (served_fraction - 0.8).abs() < 1e-12
            ));
            let mut ports = PortSlots {
                thermal: vec![
                    ThermalAccumulator::new(ZoneId(1)),
                    ThermalAccumulator::new(ZoneId(2)),
                ],
                ..PortSlots::default()
            };
            hvac.write_zone_thermal_contributions(
                &mut ports,
                10_000.0,
                0.0,
                ThermalCategory::HvacHeating,
            )
            .unwrap();
            let served = ports.thermal[0].sensible_for_category(ThermalCategory::HvacHeating);
            let duct_loss = ports.thermal[1].sensible_for_category(ThermalCategory::DuctLoss);
            assert!(
                (served - 8_000.0).abs() < 1e-9,
                "duct_zone={duct_zone_id:?}: {served}"
            );
            assert_eq!(
                duct_loss, 0.0,
                "duct_zone={duct_zone_id:?} must carry zero DuctLoss"
            );
            let mut decls = vec![PortDeclaration::electrical()];
            hvac.rebuild_thermal_ports(&mut decls, false);
            assert!(
                !decls
                    .iter()
                    .any(|p| p.port_type == PortType::Thermal && p.zone == Some(ZoneId(2))),
                "Tier-1 explicit DSE declares no duct-zone thermal port"
            );
        }
    }

    #[test]
    fn tier3_already_modeled_splits_served_duct_and_outdoor_without_regain() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &static_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        let (served_frac, duct_frac) = match hvac.duct_distribution {
            DuctDistributionState::Static {
                served_fraction,
                duct_loss_fraction,
            } => (served_fraction, duct_loss_fraction),
            ref other => panic!("expected static AlreadyModeled, got {other:?}"),
        };
        let expected = calculate_duct_distribution(
            &DuctDseInput {
                zone_type: parse_ashrae152_zone_type("attic_vented").unwrap(),
                latitude_deg: 40.0,
                longitude_deg: -100.0,
                house_volume_m3: 340.0,
                supply_leakage_frac: 0.10,
                supply_leakage_class: None,
                supply_area_m2: 9.29,
                supply_r_nominal_m2_k_w: 1.76,
                return_leakage_frac: 0.06,
                return_leakage_class: None,
                return_area_m2: 4.65,
                return_r_nominal_m2_k_w: 1.76,
                is_heating: true,
                capacity_w: 10_000.0,
                fan_flow_m3_s: 0.47,
                n_speeds: 1,
                capacity_low_w: None,
                fan_flow_low_m3_s: None,
                is_heat_pump: false,
                burial_depth_m: None,
                soil_conductivity_w_m_k: None,
            },
            ThermalRegainPolicy::AlreadyModeled,
        )
        .unwrap();
        assert!((served_frac - expected.served_fraction).abs() < 1e-12);
        assert!((duct_frac - expected.duct_fraction).abs() < 1e-12);
        assert!(served_frac > 0.0 && served_frac < 1.0);
        assert!(duct_frac > 0.0);
        assert!(served_frac + duct_frac < 1.0, "outdoor share remains");
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..PortSlots::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .unwrap();
        let served = ports.thermal[0].sensible_for_category(ThermalCategory::HvacHeating);
        let duct = ports.thermal[1].sensible_for_category(ThermalCategory::DuctLoss);
        assert!((served - served_frac * 10_000.0).abs() < 1e-9);
        assert!((duct - duct_frac * 10_000.0).abs() < 1e-9);
        assert!((served + duct) < 10_000.0, "outdoor share is discarded");
    }

    #[test]
    fn tier3_credit_without_modeled_duct_zone_discards_remainder_outdoors() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &static_duct_config(None),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        let served_frac = match hvac.duct_distribution {
            DuctDistributionState::Static {
                served_fraction,
                duct_loss_fraction,
            } => {
                assert_eq!(duct_loss_fraction, 0.0);
                served_fraction
            }
            ref other => panic!("expected static Credit, got {other:?}"),
        };
        assert!(served_frac > 0.0 && served_frac <= 1.0);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .unwrap();
        let served = ports.thermal[0].sensible_for_category(ThermalCategory::HvacHeating);
        assert!((served - served_frac * 10_000.0).abs() < 1e-9);
    }

    #[test]
    fn tier1_explicit_dse_precedes_a_conditioned_duct_location() {
        let mut hvac = make_hvac();
        let mut duct = static_duct_config(Some(1));
        duct.dse_heat = Some(0.8);
        hvac.init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.47))
            .unwrap();

        assert_eq!(hvac.effective_duct_dse(), 0.8);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .unwrap();
        assert_eq!(
            ports.thermal[0].sensible_for_category(ThermalCategory::HvacHeating),
            8_000.0
        );
        assert_eq!(
            ports.thermal[0].sensible_for_category(ThermalCategory::DuctLoss),
            0.0
        );
    }

    #[test]
    fn tier4_conditioned_space_and_absent_ducts_are_unity() {
        let mut conditioned = make_hvac();
        let duct = static_duct_config(Some(1));
        conditioned
            .init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.47))
            .unwrap();
        assert_eq!(conditioned.effective_duct_dse(), 1.0);
        assert!((conditioned.config.zone_heat_fractions[0].1 - 1.0).abs() < 1e-12);

        let mut absent = make_hvac();
        absent
            .init_duct_distribution(&DuctConfig::default(), &distribution_inputs(10_000.0, 0.47))
            .unwrap();
        assert_eq!(absent.effective_duct_dse(), 1.0);
        assert!((absent.config.zone_heat_fractions[0].1 - 1.0).abs() < 1e-12);
    }

    #[test]
    fn tier3_static_split_uses_configured_site_coordinates() {
        let mut denver = make_hvac();
        let mut denver_duct = static_duct_config(Some(2));
        denver_duct.duct_latitude_deg = Some(40.01);
        denver_duct.duct_longitude_deg = Some(-105.27);
        denver
            .init_duct_distribution(&denver_duct, &distribution_inputs(10_000.0, 0.47))
            .unwrap();

        let mut phoenix = make_hvac();
        let mut phoenix_duct = static_duct_config(Some(2));
        phoenix_duct.duct_latitude_deg = Some(33.45);
        phoenix_duct.duct_longitude_deg = Some(-112.02);
        phoenix
            .init_duct_distribution(&phoenix_duct, &distribution_inputs(10_000.0, 0.47))
            .unwrap();

        let mut legacy = make_hvac();
        legacy
            .init_duct_distribution(
                &static_duct_config(Some(2)),
                &distribution_inputs(10_000.0, 0.47),
            )
            .unwrap();

        assert!(
            (denver.effective_duct_dse() - phoenix.effective_duct_dse()).abs() > 1e-6,
            "distinct configured sites must resolve distinct ASHRAE 152 stations: Denver {} vs Phoenix {}",
            denver.effective_duct_dse(),
            phoenix.effective_duct_dse()
        );
        assert!(
            (legacy.effective_duct_dse() - denver.effective_duct_dse()).abs() > 1e-6,
            "an absent site must not equal the configured Denver site"
        );
    }

    #[test]
    fn tier3_already_modeled_caps_served_share_for_extreme_return_dominance() {
        let mut hvac = make_hvac();
        let duct = DuctConfig {
            duct_zone_id: Some(2),
            duct_zone_type: Some("attic_vented".to_string()),
            duct_house_volume_m3: Some(1_000.0),
            duct_supply_leakage_frac: Some(0.0),
            duct_return_leakage_frac: Some(0.5),
            duct_supply_area_m2: Some(9.29),
            duct_return_area_m2: Some(4.65),
            duct_supply_r_m2_k_w: Some(1.76),
            duct_return_r_m2_k_w: Some(1.76),
            ..DuctConfig::default()
        };
        hvac.init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.566))
            .expect("return-dominant ducts must split conservatively");
        match hvac.duct_distribution {
            DuctDistributionState::Static {
                served_fraction,
                duct_loss_fraction,
            } => {
                assert!(
                    served_fraction > 0.0 && served_fraction < 1.0,
                    "served share must be capped below unity for return-dominant ducts: {served_fraction}"
                );
                assert!(
                    duct_loss_fraction > 0.0 && duct_loss_fraction < 1.0,
                    "duct loss must preserve the physical 1 - DE share: {duct_loss_fraction}"
                );
                assert!(
                    (served_fraction + duct_loss_fraction - 1.0).abs() < 1e-12,
                    "served and duct shares must sum to 1: {served_fraction} + {duct_loss_fraction}"
                );
            }
            ref other => panic!("expected Tier 3 static split, got {other:?}"),
        }
    }

    #[test]
    fn tier2_dynamic_requires_context_and_falls_back_on_unknown_direction() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        assert!(hvac.dynamic_ducts_active());
        let env = env_with_zones();
        let err = hvac
            .resolve_dynamic_duct(&env)
            .expect_err("missing context must fail closed");
        assert!(err.to_string().contains("DuctStepContext"));

        hvac.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.02,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        });
        assert!(matches!(
            hvac.resolve_dynamic_duct(&env).unwrap(),
            DynamicDuctResolution::Dynamic { .. }
        ));

        hvac.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.0,
            mechanical_exhaust_m3_s: 0.0,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        });
        let fallback = hvac.resolve_dynamic_duct(&env).unwrap();
        assert!(matches!(
            fallback,
            DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            } if served_fraction > 0.0 && duct_loss_fraction > 0.0
        ));
        assert!(
            !hvac.dynamic_duct_direction_warned.try_fire(),
            "the unknown-direction diagnostic latches once"
        );
    }

    #[test]
    fn simple_dynamic_delivery_uses_pre_duct_airstream_for_loss_telemetry() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        hvac.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.02,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        });
        let env = env_with_zones();
        let resolution = hvac.resolve_dynamic_duct(&env).unwrap();
        let step = super::resolve_simple_heating_dynamic(&resolution, 5_000.0, 2_000.0).unwrap();
        let super::SimpleDynamicStep::Dynamic { plr, delivery } = step else {
            panic!("the complete geometry must resolve dynamically");
        };
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = resolution
        else {
            panic!("the complete geometry must resolve dynamically");
        };
        let model = hares_physics::duct_model::LinearAirstreamModel {
            full_on_sensible_w: 5_000.0,
            full_on_latent_w: 0.0,
        };
        let forward =
            super::forward_dynamic_at_plr(&stage, &conditions, &context, &model, plr).unwrap();
        let expected = 5_000.0 * plr - forward.served_sensible_w - forward.served_latent_w;
        assert!(expected > 0.0, "the fixture must have a positive duct loss");
        assert!(
            (delivery.duct_loss_w - expected).abs() < 1.0e-9,
            "loss telemetry must use pre-duct airstream heat: expected {expected}, got {}",
            delivery.duct_loss_w
        );
    }

    #[test]
    fn dynamic_loss_telemetry_preserves_net_loss_when_the_duct_zone_adds_some_heat() {
        let mut hvac = make_hvac();
        let mut duct = complete_duct_config(Some(2));
        duct.duct_supply_ua_w_k = Some(0.01);
        duct.duct_return_ua_w_k = Some(0.01);
        duct.duct_supply_leakage_frac = Some(0.05);
        duct.duct_return_leakage_frac = Some(0.03);
        hvac.init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.47))
            .unwrap();
        hvac.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s: 0.03,
            mechanical_supply_m3_s: 0.02,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        });
        let mut env = env_with_zones();
        env.zones
            .iter_mut()
            .find(|zone| zone.id == ZoneId(2))
            .expect("the duct zone exists")
            .temperature_c = 30.0;
        env.weather.outdoor_temp_c = -50.0;
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = hvac.resolve_dynamic_duct(&env).unwrap()
        else {
            panic!("the complete geometry must resolve dynamically");
        };
        let model = hares_physics::duct_model::LinearAirstreamModel {
            full_on_sensible_w: 5_000.0,
            full_on_latent_w: 0.0,
        };
        let forward =
            super::forward_dynamic_at_plr(&stage, &conditions, &context, &model, 1.0).unwrap();
        assert!(
            forward.duct_zone_sensible_w < 0.0,
            "the warm duct zone must add some heat to the heating airstream"
        );
        assert!(
            forward.infiltration_sensible_w < 0.0,
            "cold duct-driven infiltration must remove heat from the served zone"
        );
        let expected = 5_000.0 - forward.served_sensible_w - forward.served_latent_w;
        assert!(
            expected > 0.0,
            "the infiltration loss must exceed the duct-zone heat gain: expected={expected}, duct_zone={}, infiltration={}, served_sensible={}, served_latent={}",
            forward.duct_zone_sensible_w,
            forward.infiltration_sensible_w,
            forward.served_sensible_w,
            forward.served_latent_w
        );
        let delivery = super::dynamic_delivery_from_forward(&forward, 5_000.0, false);
        assert!(
            (delivery.duct_loss_w - expected).abs() < 1.0e-9,
            "a small duct-zone heat gain must not erase the larger net loss: expected {expected}, got {}",
            delivery.duct_loss_w
        );
    }

    #[test]
    fn tier2_dynamic_init_rejects_supply_leakage_above_bypass() {
        let mut hvac = make_hvac();
        let mut duct = complete_duct_config(Some(2));
        duct.duct_supply_leakage_frac = Some(0.99);
        duct.duct_supply_ua_w_k = Some(1_000.0);
        let err = hvac
            .init_duct_distribution(&duct, &distribution_inputs(10_000.0, 0.47))
            .expect_err("f_s >= B_s must fail closed");
        assert!(err.to_string().contains("k = B_s - f_s"), "got {err}");
    }

    #[test]
    fn dynamic_ports_declare_duct_zone_and_humidity_when_enabled() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        let mut decls = vec![PortDeclaration::electrical()];
        hvac.rebuild_thermal_ports(&mut decls, true);
        assert!(
            decls
                .iter()
                .any(|p| p.port_type == PortType::Thermal && p.zone == Some(ZoneId(1)))
        );
        assert!(
            decls
                .iter()
                .any(|p| p.port_type == PortType::Thermal && p.zone == Some(ZoneId(2)))
        );
        assert!(
            decls
                .iter()
                .any(|p| p.port_type == PortType::Humidity && p.zone == Some(ZoneId(1)))
        );
        assert!(
            decls
                .iter()
                .any(|p| p.port_type == PortType::Humidity && p.zone == Some(ZoneId(2)))
        );
    }

    #[test]
    fn tier3_return_dominant_static_fallback_initializes_heating_and_cooling() {
        for (label, season, lat, lon, cap_w, flow_m3_s) in [
            (
                "heating",
                DuctSeason::Heating,
                39.74,
                -104.87,
                10_000.0,
                0.47,
            ),
            (
                "cooling",
                DuctSeason::Cooling,
                25.79,
                -80.29,
                10_550.0,
                0.472,
            ),
        ] {
            let mut hvac = make_hvac();
            let duct = DuctConfig {
                duct_zone_id: Some(2),
                duct_zone_type: Some("attic_vented".to_string()),
                duct_house_volume_m3: Some(550.0),
                duct_supply_leakage_frac: Some(0.05),
                duct_return_leakage_frac: Some(0.15),
                duct_supply_area_m2: Some(20.0),
                duct_return_area_m2: Some(10.0),
                duct_supply_r_m2_k_w: Some(1.4),
                duct_return_r_m2_k_w: Some(1.4),
                duct_latitude_deg: Some(lat),
                duct_longitude_deg: Some(lon),
                ..DuctConfig::default()
            };
            let inputs = DuctDistributionInputs {
                season,
                ..distribution_inputs(cap_w, flow_m3_s)
            };
            hvac.init_duct_distribution(&duct, &inputs)
                .unwrap_or_else(|err| {
                    panic!(
                        "Tier 3 AlreadyModeled init must accept valid return-dominant {label} \
                         ducts, got error: {err}"
                    )
                });
            match hvac.duct_distribution {
                DuctDistributionState::Static {
                    served_fraction,
                    duct_loss_fraction,
                } => {
                    assert!(
                        served_fraction > 0.0 && served_fraction <= 1.0,
                        "{label} served_fraction out of range: {served_fraction}"
                    );
                    assert!(
                        (0.0..=1.0).contains(&duct_loss_fraction),
                        "{label} duct_loss_fraction out of range: {duct_loss_fraction}"
                    );
                    assert!(
                        served_fraction + duct_loss_fraction <= 1.0 + 1e-12,
                        "{label} served + duct must not exceed 1.0: {served_fraction} + {duct_loss_fraction}"
                    );
                }
                ref other => panic!("{label}: expected Tier 3 static split, got {other:?}"),
            }
        }
    }
    /// A dynamic-heating forward result whose latent moisture exchange
    /// outweighs its sensible delivery has no net heating and must hold off;
    /// only a positive net delivery proceeds.
    #[test]
    fn dynamic_heating_delivery_holds_off_net_negative_forward_results() {
        use super::dynamic_heating_delivery_holds_off;

        assert!(dynamic_heating_delivery_holds_off(0.787, -4.797));
        assert!(dynamic_heating_delivery_holds_off(0.0, 0.0));
        assert!(dynamic_heating_delivery_holds_off(-1.0, 5.0));
        assert!(dynamic_heating_delivery_holds_off(500.0, -500.0));
        assert!(!dynamic_heating_delivery_holds_off(500.0, 100.0));
        assert!(!dynamic_heating_delivery_holds_off(500.0, -100.0));
    }

    /// A dynamic-cooling forward result with no net cooling must hold off:
    /// no sensible cooling or latent gain at least matching sensible cooling
    /// removed. A net-cooling result, including positive duct moisture gain,
    /// proceeds.
    #[test]
    fn dynamic_cooling_delivery_holds_off_net_non_cooling_forward_results() {
        use super::dynamic_cooling_delivery_holds_off;

        assert!(dynamic_cooling_delivery_holds_off(0.0, 0.0));
        assert!(dynamic_cooling_delivery_holds_off(1.0, -5.0));
        assert!(dynamic_cooling_delivery_holds_off(-1.0, 5.0));
        assert!(dynamic_cooling_delivery_holds_off(-500.0, 500.0));
        assert!(!dynamic_cooling_delivery_holds_off(-500.0, -100.0));
        assert!(!dynamic_cooling_delivery_holds_off(-500.0, 100.0));
    }

    #[test]
    fn snapshot_rejects_loss_routing_without_a_distinct_duct_zone() {
        let mut static_hvac = make_hvac();
        static_hvac
            .init_duct_distribution(
                &static_duct_config(Some(2)),
                &distribution_inputs(10_000.0, 0.47),
            )
            .unwrap();
        let static_snapshot = static_hvac.duct_snapshot();
        let DuctDistributionStateSnapshot::Static {
            duct_loss_fraction, ..
        } = static_snapshot.distribution
        else {
            panic!("the static fixture captures a static distribution");
        };
        assert!(duct_loss_fraction > 0.0);
        for invalid_zone in [None, Some(1)] {
            let mut snapshot = static_snapshot.clone();
            snapshot.config.duct_zone_id = invalid_zone;
            let Err(err) = snapshot.into_validated("static furnace", Some(ZoneId(1))) else {
                panic!("a static loss without a distinct duct zone must be rejected");
            };
            assert!(err.to_string().contains("duct zone"), "{err}");
        }

        let mut dynamic_hvac = make_hvac();
        dynamic_hvac
            .init_duct_distribution(
                &complete_duct_config(Some(2)),
                &distribution_inputs(10_000.0, 0.47),
            )
            .unwrap();
        let dynamic_snapshot = dynamic_hvac.duct_snapshot();
        for invalid_zone in [None, Some(1)] {
            let mut snapshot = dynamic_snapshot.clone();
            snapshot.config.duct_zone_id = invalid_zone;
            let Err(err) = snapshot.into_validated("dynamic furnace", Some(ZoneId(1))) else {
                panic!("dynamic geometry without a distinct duct zone must be rejected");
            };
            assert!(err.to_string().contains("duct zone"), "{err}");
        }
    }

    #[test]
    fn snapshot_rejects_dynamic_fallback_shares_above_gross_output() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .unwrap();
        let mut snapshot = hvac.duct_snapshot();
        let DuctDistributionStateSnapshot::Dynamic { fallback, .. } = &mut snapshot.distribution
        else {
            panic!("the complete fixture captures dynamic geometry");
        };
        *fallback = DuctFallbackSnapshot::Ok(StaticSplitSnapshot {
            served_fraction: 0.8,
            duct_loss_fraction: 0.5,
        });

        let Err(err) = snapshot.into_validated("dynamic furnace", Some(ZoneId(1))) else {
            panic!("fallback shares above gross output must be rejected");
        };
        assert!(err.to_string().contains("must not exceed 1.0"), "{err}");
    }

    #[test]
    fn recompute_duct_ua_preserves_exact_prior_and_implied_film_delta() {
        assert_eq!(
            super::recompute_duct_ua("supply", 25.0, Some(1.0), Some(20.0), 1.0).unwrap(),
            25.0,
            "an unchanged R-value keeps the exact prior UA"
        );
        let with_film =
            super::recompute_duct_ua("supply", 20.0, Some(0.5), Some(20.0), 1.5).unwrap();
        assert!(
            (with_film - 10.0).abs() < 1e-12,
            "area=20, old_ua=20, old_r=0.5 implies film=0.5 and new_ua=20/(1.5+0.5)=10, got {with_film}"
        );
        let scaled_no_area =
            super::recompute_duct_ua("return", 12.0, Some(2.0), None, 4.0).unwrap();
        assert!(
            (scaled_no_area - 6.0).abs() < 1e-12,
            "without area the UA scales by old_r/new_r, got {scaled_no_area}"
        );
        assert_eq!(
            super::recompute_duct_ua("supply", 0.0, Some(1.0), Some(20.0), 2.0).unwrap(),
            0.0,
            "a zero prior conductance stays at zero"
        );
        let err = super::recompute_duct_ua("supply", f64::NAN, Some(1.0), Some(20.0), 2.0)
            .expect_err("a non-finite prior UA fails closed");
        assert!(err.to_string().contains("supply duct UA"), "{err}");
    }

    #[test]
    fn two_step_r_then_leakage_activation_matches_combined_dynamic_ua() {
        let latent_dynamic_ducts = || DuctConfig {
            duct_zone_id: Some(2),
            duct_zone_type: Some("attic_vented".to_string()),
            duct_house_volume_m3: Some(500.0),
            duct_supply_ua_w_k: Some(30.0),
            duct_return_ua_w_k: Some(12.0),
            duct_supply_area_m2: Some(20.0),
            duct_return_area_m2: Some(10.0),
            duct_supply_r_m2_k_w: Some(1.0),
            duct_return_r_m2_k_w: Some(1.0),
            ..DuctConfig::default()
        };

        let mut combined = make_hvac();
        combined
            .init_duct_distribution(&latent_dynamic_ducts(), &distribution_inputs(50_000.0, 1.0))
            .expect("combined latent-dynamic init");
        assert_eq!(
            combined.duct_readback().mode,
            crate::DuctDistributionMode::Static
        );
        combined
            .apply_duct_sealing_update(crate::DuctSealingUpdate {
                supply_leakage_frac: Some(0.05),
                return_leakage_frac: Some(0.03),
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..crate::DuctSealingUpdate::default()
            })
            .expect("combined update applies");

        let mut two_step = make_hvac();
        two_step
            .init_duct_distribution(&latent_dynamic_ducts(), &distribution_inputs(50_000.0, 1.0))
            .expect("two-step latent-dynamic init");
        two_step
            .apply_duct_sealing_update(crate::DuctSealingUpdate {
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..crate::DuctSealingUpdate::default()
            })
            .expect("R-only update applies");
        two_step
            .apply_duct_sealing_update(crate::DuctSealingUpdate {
                supply_leakage_frac: Some(0.05),
                return_leakage_frac: Some(0.03),
                ..crate::DuctSealingUpdate::default()
            })
            .expect("leakage activation applies");

        let combined_rb = combined.duct_readback();
        let two_step_rb = two_step.duct_readback();
        assert_eq!(combined_rb.mode, crate::DuctDistributionMode::Dynamic);
        assert_eq!(two_step_rb.mode, crate::DuctDistributionMode::Dynamic);
        assert_eq!(combined_rb.supply_ua_w_k, 5.0);
        assert_eq!(
            two_step_rb.supply_ua_w_k, combined_rb.supply_ua_w_k,
            "two-step R-then-leakage activation must recompute dynamic supply UA to match \
             combined activation (got {}, expected {})",
            two_step_rb.supply_ua_w_k, combined_rb.supply_ua_w_k
        );
        assert_eq!(
            two_step_rb.return_ua_w_k, combined_rb.return_ua_w_k,
            "two-step R-then-leakage activation must recompute dynamic return UA to match \
             combined activation (got {}, expected {})",
            two_step_rb.return_ua_w_k, combined_rb.return_ua_w_k
        );
    }

    #[test]
    fn duct_snapshot_restore_cannot_override_live_sealing_capability() {
        // Ductless unit (resolved unity distribution with duct sealing disabled)
        // must never gain live duct-sealing support from a persisted snapshot.
        let mut ductless = make_hvac();
        ductless
            .init_duct_distribution(&DuctConfig::default(), &distribution_inputs(10_000.0, 0.47))
            .expect("ductless unity init");
        ductless.disable_duct_sealing();
        assert!(!ductless.supports_duct_sealing());
        let ductless_before = ductless.duct_snapshot();

        let mut forged_enable = ductless_before.clone();
        forged_enable.sealing_supported = true;
        let err = ductless
            .validate_duct_snapshot(forged_enable)
            .err()
            .expect("a forged sealing-supported snapshot must fail closed");
        assert!(
            err.to_string().contains("sealing support"),
            "rejection names the capability mismatch: {err}"
        );
        assert_eq!(
            ductless.duct_snapshot(),
            ductless_before,
            "a rejected snapshot leaves the ductless unit untouched"
        );

        // Ducted unit must never lose live duct-sealing support from a persisted
        // snapshot declaring sealing_supported=false.
        let mut ducted = make_hvac();
        ducted
            .init_duct_distribution(&DuctConfig::default(), &distribution_inputs(10_000.0, 0.47))
            .expect("ducted init");
        assert!(ducted.supports_duct_sealing());
        let ducted_before = ducted.duct_snapshot();

        let mut forged_disable = ducted_before.clone();
        forged_disable.sealing_supported = false;
        let err = ducted
            .validate_duct_snapshot(forged_disable)
            .err()
            .expect("a forged sealing-unsupported snapshot must fail closed");
        assert!(
            err.to_string().contains("sealing support"),
            "rejection names the capability mismatch: {err}"
        );
        assert_eq!(
            ducted.duct_snapshot(),
            ducted_before,
            "a rejected snapshot leaves the ducted unit untouched"
        );
    }

    #[test]
    fn duct_snapshot_restore_round_trips_a_matching_capability() {
        let mut ductless = make_hvac();
        ductless
            .init_duct_distribution(&DuctConfig::default(), &distribution_inputs(10_000.0, 0.47))
            .expect("ductless unity init");
        ductless.disable_duct_sealing();
        let ductless_snapshot = ductless.duct_snapshot();
        let validated = ductless
            .validate_duct_snapshot(ductless_snapshot.clone())
            .expect("a matching ductless snapshot validates");
        ductless.commit_duct_snapshot(validated);
        assert_eq!(ductless.duct_snapshot(), ductless_snapshot);
        assert!(!ductless.supports_duct_sealing());

        let mut ducted = make_hvac();
        ducted
            .init_duct_distribution(&DuctConfig::default(), &distribution_inputs(10_000.0, 0.47))
            .expect("ducted init");
        let ducted_snapshot = ducted.duct_snapshot();
        let validated = ducted
            .validate_duct_snapshot(ducted_snapshot.clone())
            .expect("a matching ducted snapshot validates");
        ducted.commit_duct_snapshot(validated);
        assert_eq!(ducted.duct_snapshot(), ducted_snapshot);
        assert!(ducted.supports_duct_sealing());
    }

    #[test]
    fn unmodified_duct_state_is_omitted_from_checkpoint_and_restored_from_init() {
        let mut hvac = make_hvac();
        hvac.init_duct_distribution(
            &complete_duct_config(Some(2)),
            &distribution_inputs(10_000.0, 0.47),
        )
        .expect("ducted init");
        let initial = hvac.duct_snapshot();
        assert!(
            hvac.duct_checkpoint_snapshot().is_none(),
            "init-derived duct state must not duplicate the config in every checkpoint"
        );

        hvac.apply_duct_sealing_update(crate::DuctSealingUpdate {
            supply_leakage_frac: Some(0.01),
            ..crate::DuctSealingUpdate::default()
        })
        .expect("live duct sealing update");
        let modified = hvac.duct_snapshot();
        assert_ne!(modified, initial);
        assert_eq!(hvac.duct_checkpoint_snapshot(), Some(modified));

        let validated = hvac
            .validate_initial_duct_snapshot()
            .expect("the init-time snapshot validates against the live unit");
        hvac.commit_initial_duct_snapshot(validated);
        assert_eq!(hvac.duct_snapshot(), initial);
        assert!(
            hvac.duct_checkpoint_snapshot().is_none(),
            "restoring an unmodified checkpoint clears the modified marker"
        );
    }
}
