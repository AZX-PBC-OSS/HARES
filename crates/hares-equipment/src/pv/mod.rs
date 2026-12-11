//! Photovoltaic panel equipment model.
//!
//! # Reactive-power sign convention (§3.14 of the PF implementation plan)
//!
//! PV uses ONE signed bus reactive power `Q` on every channel (port,
//! [`CoreOutput`], telemetry): **positive = inductive/absorbing vars,
//! negative = supplying vars**, matching [`CoreFlows::reactive_power_var`]
//! and the house total. A generating PV at pf < 1 *supplies* vars, so its
//! baseline bus Q is negative (`-|P_gen| · tan(acos(pf))`). A commanded
//! [`ControlSignal::ReactiveSetpoint`] passes through as-commanded (positive
//! = absorb). Active power remains `Generation(+|P|)` on [`CoreOutput`] and
//! negated on the port (generation subtracts from the load accumulator).

mod array_config;
pub mod bifacial;
pub mod config;
pub mod iam;
pub mod inverter;
mod lut;
pub mod shading;
pub mod soiling;

pub use array_config::{ArrayType, ModuleType, PvArray, PvArraySpec, surface_id_for_orientation};
pub use bifacial::{
    GroundViewFactorInputs, GroundViewFactorModel, OppositeSurfaceInputs, OppositeSurfaceModel,
    PvBifacialConfig, ResolvedBifacial,
};
pub use config::{
    PV_DC_AC_RATIO_MAX, PV_DC_AC_RATIO_MIN, PV_DC_AC_RATIO_WARN_HIGH, PV_DC_AC_RATIO_WARN_LOW,
    PvConfig, PvOrientation,
};
pub use iam::{PvIamConfig, ResolvedIam};
pub use inverter::{PvInverterModelConfig, ResolvedInverterModel};
use lut::{InterpolationMethod, PvLut};
pub use shading::{PvShadingConfig, ResolvedShading, ShadingFactors, tilted_sky_view_ratio};

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use chrono::Datelike;
use hares_physics::zip::{ResolvedZip, ZipLoad};
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput, CorePerformance,
    CoreState, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId,
    ExecutionStage, FuelType, HaresError, InverterPriority, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, SurfaceIrradiance, Telemetry, TelemetryField, Warning,
    telemetry_keys as tk,
};
use serde::{Deserialize, Serialize};

use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use crate::config::constructor_equipment_id;
use crate::der1547::{Der1547Controller, Der1547State, trip_reason};

/// Nominal operating cell temperature for SAM PVWatts v8 open-rack (array_type=0).
///
/// SAM PVWatts v8 defaults: OpenRack = 45°C, RoofMounted = 49°C,
/// InsulatedBack = 49°C (`cmod_pvwattsv5.cpp:195-197`, `lib_pvwatts.h:26`).
/// HARES uses the open-rack default (most common residential configuration).
const DEFAULT_NOCT_C: f64 = 45.0;
const DEFAULT_INVERTER_EFFICIENCY: f64 = 0.96;
const DEFAULT_SURFACE_RESOLUTION_DEG: f64 = 5.0;
const DEFAULT_T_REF_C: f64 = 25.0;
const DEFAULT_POWER_FACTOR: f64 = 1.0;
/// Temperature coefficient of power for the default Standard module type (PVWatts v8).
const DEFAULT_GAMMA_PER_C: f64 = -0.0047;
/// PVWatts v5 default DC-side system loss fraction (14%).
///
/// The PVWatts v5 default system losses of 14% are defined multiplicatively
/// from component loss multipliers (NREL/TP-7A40-80694, Dobos 2014):
///
/// | Component              | Multiplier |
/// |------------------------|------------|
/// | Soiling                | 0.98       |
/// | Shading                | 0.97       |
/// | Snow                   | 1.00       |
/// | Mismatch               | 0.98       |
/// | Wiring                 | 0.98       |
/// | Connections            | 0.995      |
/// | Light-induced degradation | 0.985   |
/// | Nameplate rating       | 0.99       |
/// | Age                    | 1.00       |
/// | Availability           | 0.97       |
///
/// Product: 0.98×0.97×0.98×0.98×0.995×0.985×0.99×0.97 ≈ 0.86 → loss ≈ 14%.
/// HARES applies this as a linear post-temperature DC derate for simplicity
/// (Δ ≈ 0.07 percentage points vs multiplicative on the 14% default).
const DEFAULT_SYSTEM_LOSSES_FRACTION: f64 = 0.14;
/// Static soiling multiplier in the PVWatts v5 default loss breakdown.
///
/// The 0.98 soiling component (2% loss) is baked into the PVWatts v5 14%
/// default system losses. When a dynamic soiling model (e.g., Kimber) is
/// active, this static component must be removed from
/// `system_losses_fraction` to avoid double-counting.
///
/// Reference: NREL/TP-7A40-80694 (PVWatts Version 5 Manual, Dobos 2014),
/// Table 2: DC-to-AC Derate Factors. Soiling = 0.98 (2.0%).
const PVWATTS_SOILING_COMPONENT: f64 = 0.02;
const IRRADIANCE_AT_STC_W_M2: f64 = 1_000.0;
const NOCT_REFERENCE_TEMP_C: f64 = 20.0;
const NOCT_REFERENCE_IRRADIANCE_W_M2: f64 = 800.0;

/// Wind-corrected SAM-NOCT heat loss coefficients.
///
/// The SAM-NOCT cell temperature model (used by PVWatts v8) adds a wind
/// correction factor to the basic NOCT formula:
///
///   T_cell = T_amb + (E_POA / 800) * (NOCT - 20) * (9.5 / (5.7 + 3.8 * WS))
///
/// At the NOCT reference wind speed of 1 m/s the factor is exactly 1.0,
/// so the model degrades gracefully to the plain NOCT formula when wind
/// data is unavailable (pass WS = 1.0).
///
/// References:
///   - PVWatts v8 Technical Reference, NREL/TP-7A40-80694
///   - PVPMC: <https://pvpmc.sandia.gov/modeling-guide/2-dc-module-iv/cell-temperature/noct-cell-temperature/>
const NOCT_WIND_NUMERATOR: f64 = 9.5;
const NOCT_WIND_CONSTANT: f64 = 5.7;
const NOCT_WIND_COEFFICIENT: f64 = 3.8;

/// Compute cell temperature using the SAM-NOCT model with wind correction.
///
/// Returns °C.  At `wind_speed_m_s = 1.0` the result is identical to the
/// basic NOCT formula (backward-compatible).
#[inline]
fn cell_temperature_noct_wind(
    ambient_temp_c: f64,
    irradiance_w_m2: f64,
    noct_c: f64,
    wind_speed_m_s: f64,
) -> f64 {
    let noct_factor = (noct_c - NOCT_REFERENCE_TEMP_C) / NOCT_REFERENCE_IRRADIANCE_W_M2;
    let wind_correction = NOCT_WIND_NUMERATOR
        / (NOCT_WIND_CONSTANT + NOCT_WIND_COEFFICIENT * wind_speed_m_s.max(0.0));
    ambient_temp_c + irradiance_w_m2 * noct_factor * wind_correction
}

/// Compute direct-path (non-LUT) DC and AC power for a single array.
///
/// Used by the observer histogram to compare LUT-path results against the
/// equivalent direct computation. Only compiled when at least one of `test`
/// or `observe` is active: in stripped release builds the function is dead.
#[cfg(any(test, feature = "observe"))]
#[inline]
fn compute_direct_power(
    array: &PvArray,
    irradiance_w_m2: f64,
    ambient_temp_c: f64,
    wind_speed_m_s: f64,
    system_losses_fraction: f64,
    inverter_efficiency: f64,
) -> (f64, f64) {
    let cell_temp_c = cell_temperature_noct_wind(
        ambient_temp_c,
        irradiance_w_m2,
        array.noct_c,
        wind_speed_m_s,
    );
    let gamma = array.module_type.gamma_per_c();
    let temp_derate = (1.0 + gamma * (cell_temp_c - DEFAULT_T_REF_C)).max(0.0);
    let mut dc_power_w =
        array.capacity_w * (irradiance_w_m2 / IRRADIANCE_AT_STC_W_M2) * temp_derate;
    dc_power_w *= 1.0 - system_losses_fraction;
    let ac_power_w = (dc_power_w * inverter_efficiency).max(0.0);
    (dc_power_w, ac_power_w)
}

/// The array's front shaded plane-of-array irradiance before the
/// incidence-angle modifier and before soiling.
///
/// Mirrors the harvest's three shading branches so the `IAM_FACTOR`
/// aggregate's denominator is the shaded POA the modifier acts on, not the
/// soiled value; soiling is deliberately excluded so the ratio isolates the
/// modifier. The harvest keeps its own inline branches because its uniform
/// case multiplies soiling before the shading factor, and reusing this
/// helper there would perturb the bitwise legacy parity.
#[inline]
fn shaded_front_poa_w_m2(
    direct_w_m2: f64,
    diffuse_w_m2: f64,
    reflected_w_m2: f64,
    factors: ShadingFactors,
) -> f64 {
    if factors.is_unshaded() {
        (direct_w_m2 + diffuse_w_m2 + reflected_w_m2).max(0.0)
    } else if let Some(factor) = factors.uniform() {
        (direct_w_m2 + diffuse_w_m2 + reflected_w_m2).max(0.0) * factor
    } else {
        (direct_w_m2 * factors.beam
            + diffuse_w_m2 * factors.diffuse
            + reflected_w_m2 * factors.reflected)
            .max(0.0)
    }
}

/// The array's effective rear plane-of-array irradiance after rear shading,
/// incidence-angle modifier and rear obstruction, before the bifaciality
/// factor. Zero for a monofacial array; fails closed when an `OppositeSurface`
/// array's registered rear surface is absent from the step's weather.
fn array_rear_poa(
    env: &EnvironmentState,
    front_irr: &SurfaceIrradiance,
    array: &PvArray,
    month: u32,
) -> crate::Result<f64> {
    match &array.bifacial {
        ResolvedBifacial::None => Ok(0.0),
        ResolvedBifacial::OppositeSurface(model) => {
            let surface_id = array.rear_surface_id.ok_or_else(|| {
                HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} has an OppositeSurface bifacial model but no \
                     registered rear surface",
                    array.tilt_deg, array.azimuth_deg
                ))
            })?;
            let rear_surface = env
                .weather
                .solar_irradiance
                .iter()
                .find(|entry| entry.surface_id == surface_id)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "PV rear surface_id {surface_id} not found in weather.solar_irradiance"
                    ))
                })?;
            let shading = array.rear_shading.factors(
                env.weather.solar_altitude_deg,
                env.weather.solar_azimuth_deg,
                month,
            );
            Ok(model.rear_irradiance(
                &array.iam,
                OppositeSurfaceInputs {
                    rear_surface,
                    shading,
                },
            ))
        }
        ResolvedBifacial::GroundViewFactor(model) => {
            let inputs = GroundViewFactorInputs {
                front_aoi_rad: front_irr.angle_of_incidence_rad,
                ghi_w_m2: env.weather.ghi_w_m2.max(0.0),
                dni_w_m2: env.weather.dni_w_m2.max(0.0),
                dhi_w_m2: env.weather.dhi_w_m2.max(0.0),
                albedo: env.weather.ground_albedo,
            };
            Ok(model.rear_irradiance(&array.iam, inputs))
        }
    }
}

#[derive(Clone, Debug)]
struct ArrayStepOutput {
    dc_power_w: f64,
    ac_power_w: f64,
    /// The electrical plane-of-array irradiance (`G_elec`): the front
    /// effective POA plus the bifaciality-weighted rear POA. Published as
    /// `tk::IRRADIANCE_W_M2` and used for the DC power.
    irradiance_w_m2: f64,
    cell_temp_c: f64,
    /// The POA-weighted effective shading fraction for this array's step,
    /// aggregated into the capacity-weighted `tk::SHADING_FACTOR` telemetry.
    effective_shading: f64,
    /// The front shaded POA before the incidence-angle modifier and before
    /// soiling; the `IAM_FACTOR` aggregate's denominator.
    front_shaded_poa_w_m2: f64,
    /// The front shaded POA after the incidence-angle modifier and before
    /// soiling; the `IAM_FACTOR` aggregate's numerator.
    front_iam_poa_w_m2: f64,
    /// The effective rear POA after rear shading, incidence-angle modifier
    /// and rear obstruction, before the bifaciality factor.
    rear_poa_w_m2: f64,
    interp_method: Option<InterpolationMethod>,
    #[cfg(any(test, feature = "observe"))]
    dc_power_kw_before_losses: f64,
    #[cfg(any(test, feature = "observe"))]
    lut_path_active: bool,
}

#[derive(Serialize, Deserialize)]
struct PvCheckpoint {
    power_limit_w: Option<f64>,
    curtailment_fraction: f64,
    /// Reactive-power override [kVAR]. `None` = no override (baseline
    /// power-factor path); `Some(0.0)` is a commanded zero and forces Q = 0.
    q_setpoint_var: Option<f64>,
    inverter_priority: InverterPriority,
    power_factor: f64,
    soiling_config: Option<soiling::SoilingConfig>,
    soiling_state: Option<soiling::SoilingState>,
    /// v3: whether an explicit Q override is active (distinct from `q_setpoint_var == Some(0.0)`).
    q_setpoint_active: bool,
    /// v4: source of the active Q override (0 = none, 1 = ReactiveSetpoint,
    /// 3 = PowerSetpoint.reactive_power_var). Must be persisted alongside
    /// `q_setpoint_active`: it is a derived field that drives `q_source`
    /// telemetry and the ReactiveSetpoint invariant, so restoring
    /// `q_setpoint_active` without it would leave a stale live value after a
    /// checkpoint load onto already-stepped equipment.
    q_setpoint_source: u8,
    /// v5: the IEEE 1547 layer's run state (trip timers, the trip latch,
    /// the enter-service accumulation, the frequency-droop latch) and the
    /// unconfigured layer's excursion count and warn latch. A checkpoint
    /// taken mid-disturbance restores the inverter's exact 1547 state.
    der1547_state: Der1547State,
    der1547_unconfigured_excursions: u32,
    der1547_unconfigured_warned: bool,
    der1547_unconfigured_in_excursion: bool,
}

pub struct PV {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    arrays: Vec<PvArray>,
    /// The `(roof boundary id, collector capacity watts)` pairs the config
    /// attaches, snapshotted at init from [`PvConfig::roof_attachments`].
    /// Neither the boundary id nor an array's capacity changes after init, so
    /// the runtime list and assembly's derivation cannot diverge.
    roof_attachments: Vec<(u32, f64)>,
    surface_resolution_deg: f64,
    /// The config's nameplate as it entered, in W (SI): the read-back
    /// reports it directly, so the stored unit and the arrays' kW
    /// working values stay separate.
    capacity_w: f64,
    inverter_efficiency: f64,
    /// AC output cap imposed by physical inverter size (DC/AC ratio scenarios).
    inverter_capacity_w: Option<f64>,
    /// The resolved part-load inverter model. `None` keeps the scalar
    /// `inverter_efficiency` path (and the legacy 0-ULP arithmetic).
    inverter_model: Option<ResolvedInverterModel>,
    /// The device-terminal AC export ceiling `[W]`, distinct from the
    /// operator `power_limit_w`. `None` leaves the inverter's own clipping as
    /// the only ceiling.
    export_limit_w: Option<f64>,
    /// Whether any array resolved an active incidence-angle modifier. Gates
    /// the conditional `IAM_FACTOR` telemetry channel.
    iam_active: bool,
    /// Whether any array resolved an active bifacial model. Gates the
    /// conditional `REAR_IRRADIANCE_W_M2` telemetry channel.
    bifacial_active: bool,
    power_factor: f64,
    system_losses_fraction: f64,
    /// Effective system loss fraction after soiling-component reconciliation.
    ///
    /// When the Kimber soiling model is active (`soiling_config` is `Some`),
    /// the PVWatts static soiling component (2% = 0.02) is automatically
    /// subtracted from this value to prevent double-counting. Set in
    /// `init_typed()`.
    effective_system_losses_fraction: f64,
    power_limit_w: Option<f64>,
    curtailment_fraction: f64,
    inverter_priority: InverterPriority,
    inverter_min_pf: Option<f64>,
    /// Reactive-power override (from ReactiveSetpoint or
    /// PowerSetpoint.reactive_power_var) [kVAR]. `None` = no override, fall
    /// through to the displacement power-factor baseline; `Some(0.0)` is a
    /// *commanded zero* that forces Q = 0 even over a pf < 1 baseline.
    q_setpoint_var: Option<f64>,
    /// `true` when an explicit reactive-power override is active (set by
    /// ReactiveSetpoint or PowerSetpoint.reactive_power_var). Cleared by
    /// PowerFactorSetpoint. Provides mutual-exclusivity between explicit Q
    /// commands and the PF baseline that `Option<f64>` alone cannot express
    /// (both `None` and `Some(0.0)` are valid Q values, but a caller may
    /// need to interrogate whether an explicit override is active without
    /// inspecting the kvar magnitude).
    q_setpoint_active: bool,
    /// Source of the most recent explicit Q command: 0 = none,
    /// 1 = ReactiveSetpoint, 3 = PowerSetpoint.reactive_power_var.
    /// Used to populate the `q_source` telemetry field.
    q_setpoint_source: u8,
    /// ZIP carrier for the inverter power-factor used to derive the baseline
    /// reactive output. Only [`ZipLoad::tan_phi`] is consumed — PV is a
    /// generator, not a voltage-scaled ZIP load, so the reactive polynomial is
    /// not applied; the inverter holds the displacement PF. Kept as a
    /// [`ZipLoad`] so the `tan(acos(pf))` formula is shared with the rest of
    /// HARES via [`hares_physics::zip`] rather than duplicated inline. Updated
    /// on init and whenever a [`ControlSignal::PowerFactorSetpoint`] arrives.
    zip_pf: ZipLoad,
    luts_by_surface: HashMap<u32, PvLut>,
    last_ac_power_w: f64,
    soiling_config: Option<soiling::SoilingConfig>,
    soiling_state: Option<soiling::SoilingState>,
    /// The inverter's IEEE 1547 controller, `Some` when the config carries
    /// a `der_1547` block. Its state rides the checkpoint.
    der1547: Option<Der1547Controller>,
    /// Grid excursions seen while the layer is unconfigured (the counted
    /// event behind the run's first warning). Always 0 when configured.
    der1547_unconfigured_excursions: u32,
    der1547_unconfigured_warned: bool,
    der1547_unconfigured_in_excursion: bool,
    init_error: Option<HaresError>,
    /// Warnings raised since the last drain (init-time LUT and loss checks).
    warnings: Vec<Warning>,
}

impl PV {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let id = constructor_equipment_id(&config);
        let (arrays, init_error) = if config.is_typed() {
            (vec![], None)
        } else {
            (
                vec![],
                Some(HaresError::Equipment(
                    "PV requires typed config; raw config is unsupported".to_string(),
                )),
            )
        };

        let descriptor = EquipmentDescriptor {
            id: EquipmentId(id),
            name: config.name,
            end_use: EndUse::PV,
            equipment_type: Cow::Borrowed("PV"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::CURTAILMENT_PERCENT
                | ControlCapabilities::REACTIVE_SETPOINT
                | ControlCapabilities::POWER_FACTOR_SETPOINT
                | ControlCapabilities::INVERTER_PRIORITY_MODE,
            core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE,
            telemetry_fields: telemetry_fields(),
            zone_type: None,
        };

        let mut telemetry = Telemetry::with_capacity(20);
        telemetry.insert(tk::DC_POWER_KW, 0.0);
        telemetry.insert(tk::AC_POWER_KW, 0.0);
        telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
        telemetry.insert(tk::CELL_TEMP_C, 0.0);
        telemetry.insert(tk::IRRADIANCE_W_M2, 0.0);
        telemetry.insert(tk::INVERTER_EFFICIENCY, DEFAULT_INVERTER_EFFICIENCY);
        telemetry.insert(tk::CURTAILMENT_KW, 0.0);
        telemetry.insert(tk::INVERTER_CLIPPING_KW, 0.0);
        telemetry.insert(tk::SOILING_RATIO, 1.0);
        telemetry.insert(tk::SHADING_FACTOR, 1.0);
        telemetry.insert(tk::PV_LUT_INTERP_METHOD, 0.0);
        telemetry.insert(tk::PV_LUT_NN_FALLBACK_COUNT, 0.0);
        telemetry.insert(tk::Q_SOURCE, 0.0);
        telemetry.insert(tk::DER1547_TRIPPED, 0.0);
        telemetry.insert(tk::DER1547_TRIP_REASON, 0.0);
        telemetry.insert(tk::DER1547_RIDE_THROUGH_S, 0.0);
        telemetry.insert(tk::DER1547_ENTER_SERVICE_S, 0.0);
        telemetry.insert(tk::DER1547_FW_ADJ_PU, 0.0);
        telemetry.insert(tk::DER1547_UNCONFIGURED_EXCURSIONS, 0.0);

        Self {
            descriptor,
            ports: vec![PortDeclaration::electrical()],
            telemetry,
            core_output: CoreOutput::default(),
            arrays,
            roof_attachments: Vec::new(),
            surface_resolution_deg: DEFAULT_SURFACE_RESOLUTION_DEG,
            capacity_w: 0.0,
            inverter_efficiency: DEFAULT_INVERTER_EFFICIENCY,
            inverter_capacity_w: None,
            inverter_model: None,
            export_limit_w: None,
            iam_active: false,
            bifacial_active: false,
            power_factor: DEFAULT_POWER_FACTOR,
            system_losses_fraction: DEFAULT_SYSTEM_LOSSES_FRACTION,
            effective_system_losses_fraction: DEFAULT_SYSTEM_LOSSES_FRACTION,
            power_limit_w: None,
            curtailment_fraction: 0.0,
            inverter_priority: InverterPriority::Watt,
            inverter_min_pf: Some(0.8),
            q_setpoint_var: None,
            q_setpoint_active: false,
            q_setpoint_source: 0,
            zip_pf: ZipLoad::constant_power(),
            luts_by_surface: HashMap::new(),
            last_ac_power_w: 0.0,
            soiling_config: None,
            soiling_state: None,
            der1547: None,
            der1547_unconfigured_excursions: 0,
            der1547_unconfigured_warned: false,
            der1547_unconfigured_in_excursion: false,
            init_error,
            warnings: Vec::new(),
        }
    }

    /// Compute DC and AC power for a single PV array.
    ///
    /// Two paths exist depending on whether a SAM PVWatts lookup table (LUT)
    /// is configured for this array's surface:
    ///
    /// **Non-LUT path**: computes cell temperature via the SAM-NOCT wind
    /// model, applies temperature derating, then system losses and inverter
    /// efficiency to produce DC and AC power from tilted-surface irradiance.
    ///
    /// **LUT path**: delegates power prediction to a pre-computed SAM PVWatts
    /// LUT that maps solar geometry (zenith, azimuth), irradiance components
    /// (GHI, DNI, DHI), and ambient temperature to AC power. The LUT is
    /// assumed to have been generated **with** the PVWatts v5 default 14%
    /// system losses and 96% inverter efficiency baked in (standard SAM
    /// practice). HARES reverses these baked-in values using the LUT's
    /// embedded SAM metadata (`inv_eff` / `losses`), then re-applies its own
    /// configurable `system_losses_fraction` and `inverter_efficiency` for
    /// consistency with the non-LUT path. Legacy LUTs without SAM metadata
    /// bypass the correction (results may be biased).
    ///
    /// Both paths apply soiling and shading reduction before the power
    /// calculation. In the non-LUT path soiling/shading reduce irradiance;
    /// in the LUT path soiling/shading are applied as a DC-side derating
    /// after recovering raw DC from the LUT's AC output, keeping the
    /// inverter model boundary intact.
    ///
    /// **Numeric equivalence note:** for the current scalar-only SAM LUT
    /// metadata format (`sam_inv_eff` and `sam_losses` are single `f64`
    /// scalars in `PvLut`, parsed from PySAM `SystemDesign.inv_eff / 100.0`),
    /// this structural reordering produces `dc_power_w` and `ac_power_w`
    /// numerically identical to the pre-fix AC-side multiplication
    /// (commutative under real-number arithmetic). The DC-side structure
    /// only changes results when the LUT format gains a genuine part-load
    /// efficiency curve — which PySAM's PVWatts module does not currently
    /// expose as a vector-valued output. See T-0422 `### Known Limitations`
    /// for the concrete constraint.
    fn step_one_array(
        &self,
        env: &EnvironmentState,
        irr: &SurfaceIrradiance,
        array: &PvArray,
        soiling_ratio: f64,
        factors: ShadingFactors,
        month: u32,
    ) -> crate::Result<ArrayStepOutput> {
        // Soiling and shading reduce effective irradiance reaching the cells.
        // Applied before cell temperature and power calculations so that a
        // shaded/soiled panel also runs cooler (less absorbed irradiance as heat).
        //
        // Unshaded arrays keep the exact pre-shading expression (zero ULP
        // drift, preserving bitwise golden parity). Lumped Fixed/Monthly
        // arrays scale the summed POA by their scalar factor directly rather
        // than through the POA-weighted division, preserving their bitwise
        // fast path. Geometric variants scale each component by its own
        // view factor. An active incidence-angle modifier scales each
        // component by its own factor before the sum.
        let tilt_rad = array.tilt_deg.to_radians();
        let front_shaded_poa = shaded_front_poa_w_m2(
            irr.direct_w_m2,
            irr.diffuse_w_m2,
            irr.reflected_w_m2,
            factors,
        );
        let front_iam_poa = if array.iam.is_active() {
            (irr.direct_w_m2 * factors.beam * array.iam.beam(irr.angle_of_incidence_rad)
                + irr.diffuse_w_m2 * factors.diffuse * array.iam.diffuse(tilt_rad)
                + irr.reflected_w_m2 * factors.reflected * array.iam.ground(tilt_rad))
            .max(0.0)
        } else {
            front_shaded_poa
        };
        let irradiance_w_m2 = if array.iam.is_active() {
            front_iam_poa * soiling_ratio
        } else if factors.is_unshaded() {
            (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2).max(0.0) * soiling_ratio
        } else if let Some(factor) = factors.uniform() {
            (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2).max(0.0)
                * soiling_ratio
                * factor
        } else {
            (irr.direct_w_m2 * factors.beam
                + irr.diffuse_w_m2 * factors.diffuse
                + irr.reflected_w_m2 * factors.reflected)
                .max(0.0)
                * soiling_ratio
        };
        let effective_shading =
            factors.effective_poa_factor(irr.direct_w_m2, irr.diffuse_w_m2, irr.reflected_w_m2);
        let ambient_temp_c = env.weather.outdoor_temp_c;

        if let Some(lut) = array
            .surface_id
            .and_then(|surface_id| self.luts_by_surface.get(&surface_id))
        {
            // Solar zenith from altitude: zenith = 90° - altitude.
            // Clamped to 0° minimum (sun at zenith is 0°).
            let solar_zenith_deg = (90.0 - env.weather.solar_altitude_deg).max(0.0);
            let solar_azimuth_deg = env.weather.solar_azimuth_deg;
            let ghi = env.weather.ghi_w_m2.max(0.0);
            let dni = env.weather.dni_w_m2.max(0.0);
            let dhi = env.weather.dhi_w_m2.max(0.0);
            let (raw_lut_ac_w, interp_method) = lut.interpolate(
                solar_zenith_deg,
                solar_azimuth_deg,
                ghi,
                dni,
                dhi,
                ambient_temp_c,
            );
            let raw_lut_ac_w = raw_lut_ac_w.max(0.0);

            let cell_temp_c = cell_temperature_noct_wind(
                ambient_temp_c,
                irradiance_w_m2,
                lut.sam_noct_c().unwrap_or(array.noct_c),
                env.weather.wind_speed_m_s,
            );

            let sam_inv_eff = lut.sam_inv_eff();
            let sam_losses = lut.sam_losses();

            // T-0086 / T-0422: SAM's PVWatts already applies its own internal
            // inverter efficiency (inv_eff) and system losses (losses) when
            // producing the AC output stored in the LUT. Recover the true DC
            // power from the *raw* LUT AC (no soiling/shading), then apply
            // soiling at the DC level before re-converting through HARES'
            // inverter model. This ensures dc_power_w reflects true DC-side
            // derating rather than a post-inverter back-calculation.
            //
            // For the current scalar-only LUT metadata format (sam_inv_eff
            // and sam_losses are single f64 scalars — see lut.rs:105-106 and
            // sam_pv.py:316), soiling at DC vs AC is mathematically equivalent
            // (commutativity under real-number arithmetic). Output is
            // numerically identical to pre-fix for all LUTs this codebase
            // can currently produce. The DC-side structure only becomes
            // behaviorally meaningful when the LUT format gains a genuine
            // part-load inverter efficiency curve (not exposed by PySAM's
            // PVWatts module).
            //
            // SAM PVWatts v8 defaults: inv_eff = 96%, losses = 14%
            // (NREL/TP-7A40-80694). SSC declares both with unit "%"
            // (cmod_pvwattsv5.cpp:53-54). The Python adapter divides by
            // 100 so the Rust consumer receives fraction form (0.96, 0.14).
            let dc_no_losses = if sam_inv_eff > 0.0 && sam_inv_eff <= 1.0 {
                raw_lut_ac_w / sam_inv_eff / (1.0 - sam_losses).max(1e-9)
            } else {
                raw_lut_ac_w / self.inverter_efficiency.max(1e-9)
            };

            // Apply soiling and the effective POA shading as DC-side
            // derating. Fixed/Monthly return their exact scalar factor from
            // `effective_poa_factor`, geometric variants the POA-weighted
            // ratio.
            let dc_soiled = dc_no_losses * soiling_ratio * effective_shading;

            let (dc_power_w, ac_power_w) = if sam_inv_eff > 0.0 && sam_inv_eff <= 1.0 {
                let dc_power_w = dc_soiled * (1.0 - self.effective_system_losses_fraction);
                let ac_power_w = dc_power_w * self.inverter_efficiency;
                (dc_power_w, ac_power_w.max(0.0))
            } else {
                // Legacy LUT without SAM metadata — apply soiling at DC
                // level under the commutativity assumption. Results may be
                // biased by ~4-18% due to double-applied inverter efficiency
                // and missing internal system losses in the legacy LUT.
                let ac_power_w = dc_soiled * self.inverter_efficiency;
                (dc_soiled, ac_power_w)
            };

            // Observer capture: record LUT vs direct AC power ratio.
            #[cfg(feature = "observe")]
            {
                let (_, ac_direct) = compute_direct_power(
                    array,
                    irradiance_w_m2,
                    ambient_temp_c,
                    env.weather.wind_speed_m_s,
                    self.effective_system_losses_fraction,
                    self.inverter_efficiency,
                );
                let ratio = if ac_direct > 0.0 {
                    ac_power_w / ac_direct
                } else {
                    f64::NAN
                };
                tracing::debug!(
                    pv_lut_vs_direct_ac_diff_ratio = ratio,
                    lut_ac_w = ac_power_w,
                    direct_ac_w = ac_direct,
                    soiling_lut_path_corrected = sam_inv_eff > 0.0 && sam_inv_eff <= 1.0,
                    soiling_ratio = soiling_ratio,
                    "PV LUT vs direct comparison",
                );
            }

            // dc_power_w is already computed from dc_no_losses *
            // soiling_ratio * effective_shading * (1 - effective_system_losses_fraction)
            // above. For the current scalar-only LUT metadata format
            // this is algebraically equivalent to the pre-fix AC-side
            // multiplication; no runtime invariant check is currently
            // constructible that can distinguish DC-side from AC-side soiling
            // placement. The invariant check previously inserted here was
            // removed because it was vacuous:
            // dc_power_w <= dc_no_losses * soiling_ratio by construction
            // regardless of which side of the inverter division soiling was
            // applied on, due to effective_shading in [0,1] and losses in [0,1]
            // (algebraic identity, not a check of soiling placement).

            // dc_power_kw_before_losses: the DC recovered from the LUT AC
            // output with soiling/shading applied, before HARES' own
            // system_losses_fraction is applied. Soiling is applied here
            // rather than in dc_no_losses so the before-losses value is
            // comparable with the non-LUT path (where irradiance already
            // includes soiling).
            return Ok(ArrayStepOutput {
                dc_power_w,
                ac_power_w,
                irradiance_w_m2,
                cell_temp_c,
                effective_shading,
                front_shaded_poa_w_m2: front_shaded_poa,
                front_iam_poa_w_m2: front_iam_poa,
                rear_poa_w_m2: 0.0,
                interp_method: Some(interp_method),
                #[cfg(any(test, feature = "observe"))]
                dc_power_kw_before_losses: dc_soiled,
                #[cfg(any(test, feature = "observe"))]
                lut_path_active: true,
            });
        }

        let rear_poa_w_m2 = array_rear_poa(env, irr, array, month)?;
        // The electrical plane of array couples the bifaciality factor into
        // the rear; the thermal plane absorbs both faces' irradiance
        // unweighted (SAM PVWatts / Vogt et al. 2023). With no active
        // bifacial model the factor is 0.0 and the rear is 0.0, so both sums
        // reduce bit-for-bit to the front POA.
        let g_elec_w_m2 = irradiance_w_m2 + array.bifacial.bifaciality_factor() * rear_poa_w_m2;
        let g_thermal_w_m2 = irradiance_w_m2 + rear_poa_w_m2;

        let cell_temp_c = cell_temperature_noct_wind(
            ambient_temp_c,
            g_thermal_w_m2,
            array.noct_c,
            env.weather.wind_speed_m_s,
        );

        let gamma = array.module_type.gamma_per_c();
        let temp_derate = (1.0 + gamma * (cell_temp_c - DEFAULT_T_REF_C)).max(0.0);
        let dc_before_losses =
            array.capacity_w * (g_elec_w_m2 / IRRADIANCE_AT_STC_W_M2) * temp_derate;
        let mut dc_power_w = dc_before_losses;
        dc_power_w *= 1.0 - self.effective_system_losses_fraction;
        let ac_power_w = (dc_power_w * self.inverter_efficiency).max(0.0);

        Ok(ArrayStepOutput {
            dc_power_w,
            ac_power_w,
            irradiance_w_m2: g_elec_w_m2,
            cell_temp_c,
            effective_shading,
            front_shaded_poa_w_m2: front_shaded_poa,
            front_iam_poa_w_m2: front_iam_poa,
            rear_poa_w_m2,
            interp_method: None,
            #[cfg(any(test, feature = "observe"))]
            dc_power_kw_before_losses: dc_before_losses,
            #[cfg(any(test, feature = "observe"))]
            lut_path_active: false,
        })
    }

    fn total_dc_capacity(&self) -> f64 {
        self.arrays.iter().map(|a| a.capacity_w).sum()
    }

    /// The DC power that produces a given AC delivery through the active
    /// conversion path: the part-load model's exact inverse when one is
    /// configured, else the scalar efficiency division (bit-identical to the
    /// legacy droop back-calculation). Fails closed when a model cannot
    /// invert the target.
    fn dc_from_ac(&self, ac_w: f64) -> crate::Result<f64> {
        match &self.inverter_model {
            Some(model) => model.dc_from_ac(ac_w).map_err(|err| {
                HaresError::Equipment(format!(
                    "PV '{}': the der_1547 droop's AC reference {ac_w} W cannot be inverted to \
                     DC: {err}",
                    self.descriptor.name
                ))
            }),
            None => Ok(ac_w / self.inverter_efficiency),
        }
    }

    fn apply_inverter_limits(&self, p_w: f64, q_var: f64) -> (f64, f64) {
        let inv_cap = match self.inverter_capacity_w {
            Some(cap) => cap,
            None => {
                // When inverter capacity is not configured, default to total
                // DC capacity (1:1 DC/AC ratio). OCHRE PV.py:122 defaults
                // inverter_capacity to capacity. Defence: init_typed() always
                // resolves this, so this branch is a safety net for code paths
                // that bypass init.
                let cap = self.total_dc_capacity();
                if cap <= 0.0 {
                    return (p_w, q_var);
                }
                cap
            }
        };

        let s = (p_w * p_w + q_var * q_var).sqrt();
        if s <= inv_cap {
            return (p_w, q_var);
        }

        match self.inverter_priority {
            InverterPriority::Watt => {
                let p_out = p_w.min(inv_cap);
                let q_max = (inv_cap * inv_cap - p_out * p_out).max(0.0).sqrt();
                let mut q_out = q_var.clamp(-q_max, q_max);
                if let Some(min_pf) = self.inverter_min_pf {
                    q_out = enforce_min_pf(p_out, q_out, min_pf);
                }
                (p_out, q_out)
            }
            InverterPriority::Var => {
                let mut q_abs = q_var.abs();
                if let Some(min_pf) = self.inverter_min_pf {
                    // OCHRE: max_q_capacity = min_pf_factor * min_pf * inverter_capacity
                    // where min_pf_factor = tan(acos(min_pf)) / min_pf
                    // simplifies to: max_q_capacity = tan(acos(min_pf)) * inverter_capacity
                    let max_q_cap = libm::sin(libm::acos(min_pf)) * inv_cap;
                    // OCHRE: max_q_pf = min_pf_factor * |p|
                    // simplifies to: max_q_pf = tan(acos(min_pf)) * |p| / min_pf... no
                    // Actually from OCHRE: max_q_pf = self.inverter_min_pf_factor * -p
                    // where min_pf_factor = tan(acos(min_pf)) (the ratio Q/P at min PF)
                    let max_q_pf = libm::tan(libm::acos(min_pf)) * p_w;
                    q_abs = q_abs.min(max_q_cap).min(max_q_pf);
                } else {
                    q_abs = q_abs.min(inv_cap);
                }
                // Preserve the sign of the signed bus_q passed in (positive =
                // absorbing, negative = supplying). The previous code derived
                // the sign from `self.q_setpoint_var`, which broke under the
                // unified §3.14 convention: baseline generation has
                // q_setpoint = 0 but bus_q < 0 (supplying), so the old test
                // `q_setpoint >= 0` flipped the sign back to absorbing.
                let q_out = if q_var >= 0.0 { q_abs } else { -q_abs };
                let p_max = (inv_cap * inv_cap - q_out * q_out).max(0.0).sqrt();
                let p_out = p_w.min(p_max);
                (p_out, q_out)
            }
            InverterPriority::Cpf => {
                let scale = inv_cap / s;
                (p_w * scale, q_var * scale)
            }
        }
    }
}

fn enforce_min_pf(p: f64, q: f64, min_pf: f64) -> f64 {
    if p == 0.0 {
        return 0.0;
    }
    if p < 0.0 || min_pf >= 1.0 {
        return q;
    }
    let max_q_abs = p * (libm::tan(libm::acos(min_pf)));
    q.clamp(-max_q_abs, max_q_abs)
}

impl PV {
    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let c = config.require_typed::<PvConfig>("PV")?;
        c.validate()?;

        self.capacity_w = c.capacity_w;
        self.surface_resolution_deg = c.surface_resolution_deg();
        if !self.surface_resolution_deg.is_finite() || self.surface_resolution_deg <= 0.0 {
            return Err(HaresError::Equipment(
                "PV surface_resolution_deg must be finite and > 0".to_string(),
            ));
        }
        let orientations = c.array_orientations(&self.descriptor.name)?;
        let single_array;
        let array_specs = match &c.arrays {
            Some(specs) => specs.as_slice(),
            None => {
                single_array = [PvArraySpec {
                    capacity_w: c.capacity_w,
                    tilt_deg: c.tilt_deg,
                    azimuth_deg: c.azimuth_deg,
                    module_type: c.module_type.clone(),
                    noct_c: c.noct_c,
                    array_type: c.array_type.clone(),
                    sam_lut_path: c.sam_lut_path.clone(),
                    attached_boundary_id: c.attached_boundary_id,
                    shading: None,
                    iam: None,
                    bifacial: None,
                }];
                &single_array[..]
            }
        };
        let resolution_deg = self.surface_resolution_deg;
        self.arrays = array_specs
            .iter()
            .zip(&orientations)
            .map(|(spec, orientation)| {
                // OS-HPXML defaults.rb apply_pv_systems: module type Standard.
                let module_type = spec
                    .module_type
                    .as_deref()
                    .map(ModuleType::from_str)
                    .transpose()?
                    .unwrap_or(ModuleType::Standard);
                let array_type = spec
                    .array_type
                    .as_deref()
                    .map(ArrayType::from_str)
                    .transpose()?
                    .unwrap_or(ArrayType::OpenRack);
                // Per-array override wins; otherwise the system-level
                // fallback; otherwise unshaded / inactive.
                let shading_config = spec.shading.as_ref().or(c.shading.as_ref());
                let shading = shading_config
                    .map(|config| config.resolve(orientation.tilt_deg, orientation.azimuth_deg))
                    .transpose()?
                    .unwrap_or_default();
                let iam = spec
                    .iam
                    .as_ref()
                    .or(c.iam.as_ref())
                    .map(|config| config.resolve())
                    .transpose()?
                    .unwrap_or_default();
                let bifacial = spec
                    .bifacial
                    .as_ref()
                    .or(c.bifacial.as_ref())
                    .map(|config| config.resolve(orientation.tilt_deg.to_radians()))
                    .transpose()?
                    .unwrap_or_default();
                // The opposite-facing rear orientation and its own shading:
                // the same derivation `PvConfig::irradiance_orientations`
                // makes, so the surface the roster registers and the surface
                // this array reads cannot diverge.
                let rear_orientation = match &bifacial {
                    ResolvedBifacial::OppositeSurface(_) => Some((
                        180.0 - orientation.tilt_deg,
                        array_config::normalize_azimuth(orientation.azimuth_deg + 180.0),
                    )),
                    _ => None,
                };
                let rear_surface_id = rear_orientation
                    .map(|(tilt, azimuth)| {
                        surface_id_for_orientation(tilt, azimuth, resolution_deg)
                    })
                    .transpose()?;
                let rear_shading = match (shading_config, rear_orientation) {
                    (Some(config), Some((tilt, azimuth))) => config.resolve(tilt, azimuth)?,
                    _ => ResolvedShading::default(),
                };
                let array = PvArray {
                    tilt_deg: orientation.tilt_deg,
                    azimuth_deg: orientation.azimuth_deg,
                    capacity_w: spec.capacity_w,
                    noct_c: spec.noct_c.unwrap_or(array_type.noct_c()),
                    module_type,
                    array_type,
                    surface_id: Some(orientation.surface_id),
                    sam_lut_path: spec.sam_lut_path.clone(),
                    shading,
                    iam,
                    bifacial,
                    rear_surface_id,
                    rear_shading,
                };
                array.validate()?;
                Ok(array)
            })
            .collect::<crate::Result<Vec<_>>>()?;
        self.roof_attachments = c.roof_attachments();
        self.iam_active = self.arrays.iter().any(|array| array.iam.is_active());
        self.bifacial_active = self.arrays.iter().any(|array| array.bifacial.is_active());

        self.inverter_efficiency = c
            .inverter_efficiency
            .unwrap_or(DEFAULT_INVERTER_EFFICIENCY)
            .clamp(0.0, 1.0);

        self.inverter_capacity_w = c.inverter_capacity_w;
        // The part-load inverter model, resolved against the AC rating
        // `inverter_capacity_w` (the single source of the rating, which
        // `PvConfig::validate` requires alongside the model).
        self.inverter_model = match &c.inverter_model {
            Some(model) => {
                let p_ac0_w = self.inverter_capacity_w.ok_or_else(|| {
                    HaresError::Equipment(
                        "PV inverter_model requires inverter_capacity_w as the AC rating"
                            .to_string(),
                    )
                })?;
                Some(model.resolve(p_ac0_w)?)
            }
            None => None,
        };
        self.export_limit_w = c.export_limit_w;
        // PvConfig::validate() (called above) rejects any configured
        // power_factor that is non-finite or outside (0, 1], matching
        // battery/EV config validation — a misconfigured pf fails at init
        // rather than being silently clamped.
        self.power_factor = c.power_factor.unwrap_or(DEFAULT_POWER_FACTOR);
        // Carrier for the baseline displacement PF; tan_phi() is used in step()
        // to compute the supplying-vars reactive output. pf=1.0 (default) →
        // tan_phi = 0 → no reactive output.
        self.zip_pf = ZipLoad::reactive_only(0.0, 0.0, 1.0, self.power_factor);
        // The IEEE 1547 layer: built from the config's `der_1547` block.
        // The active electrical path's droop base is the same hardware
        // rating the conversion and apparent-power limit use: the explicit
        // inverter capacity, else total DC capacity. Preserve the legacy
        // nameplate-times-efficiency base only when that path is inactive.
        self.der1547 = match &c.der_1547 {
            Some(settings) => {
                let p_max_w = self.inverter_capacity_w.unwrap_or_else(|| {
                    if self.inverter_model.is_some() || self.export_limit_w.is_some() {
                        self.total_dc_capacity()
                    } else {
                        self.capacity_w * self.inverter_efficiency
                    }
                });
                Some(Der1547Controller::new(
                    settings,
                    p_max_w,
                    &self.descriptor.name,
                    env.grid.nominal_frequency_hz,
                )?)
            }
            None => None,
        };
        self.system_losses_fraction = c
            .system_losses_fraction
            .unwrap_or(DEFAULT_SYSTEM_LOSSES_FRACTION);
        // Diagnostic, once at init: the LUT embeds the SAM default
        // losses, so a configured loss value far from the PVWatts v5 default
        // may produce inconsistent results between the LUT and non-LUT paths.
        // The user may deliberately configure a different loss value.
        let abs_diff = (self.system_losses_fraction - DEFAULT_SYSTEM_LOSSES_FRACTION).abs();
        if abs_diff > 0.01 {
            self.warnings.push(Warning::new(
                self.descriptor.name.as_str(),
                format!(
                    "PV system_losses_fraction ({}) deviates from the PVWatts v5 \
                     default ({DEFAULT_SYSTEM_LOSSES_FRACTION}) by >1pp. If the SAM \
                     LUT was generated with default losses, the LUT and non-LUT \
                     paths may produce inconsistent results.",
                    self.system_losses_fraction
                ),
            ));
        }

        self.luts_by_surface.clear();
        for (array, orientation) in self.arrays.iter().zip(&orientations) {
            let surface_id = orientation.surface_id;
            let Some(_entry) = env
                .weather
                .solar_irradiance
                .iter()
                .find(|entry| entry.surface_id == surface_id)
            else {
                return Err(HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} (surface_id={}) has no matching SurfaceIrradiance entry",
                    array.tilt_deg, array.azimuth_deg, surface_id
                )));
            };
            if let Some(rear_id) = array.rear_surface_id
                && !env
                    .weather
                    .solar_irradiance
                    .iter()
                    .any(|entry| entry.surface_id == rear_id)
            {
                return Err(HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} has no matching rear SurfaceIrradiance entry \
                     (surface_id={rear_id})",
                    array.tilt_deg, array.azimuth_deg
                )));
            }
            if let Some(path) = array.sam_lut_path.as_deref() {
                let lut = PvLut::from_path(Path::new(path))?;
                let source = self.descriptor.name.clone();
                check_lut_location(&lut, path, &mut self.warnings, &source);

                // T-0086: warn once at load time if the LUT lacks SAM's
                // internal inverter efficiency and system losses metadata.
                // Legacy LUTs (pre-T-0086 Python adapter) and CSV LUTs omit
                // these fields; the correction defaults to the pre-T-0086
                // fallback, which may produce 4-18% systematic bias.
                let sam_inv_eff = lut.sam_inv_eff();
                if sam_inv_eff <= 0.0 || sam_inv_eff > 1.0 {
                    tracing::warn!(
                        lut_path = %path,
                        sam_inv_eff = sam_inv_eff,
                        "PV LUT lacks SAM inverter efficiency metadata; \
                         fallback applies HARES inverter_efficiency to SAM AC output. \
                         Re-generate LUT with updated sam_pv.py adapter.",
                    );
                } else {
                    // T-0556: SAM's PVWatts AC output embeds the inv_eff that was
                    // passed to it at generation time. When the LUT metadata
                    // inv_eff differs from the configured inverter_efficiency, the
                    // T-0086 correction path will recover DC from sam_inv_eff and
                    // re-apply self.inverter_efficiency — producing AC scaled by
                    // self.inverter_efficiency / sam_inv_eff. This is correct for
                    // the T-0086 use case (deliberate mismatch) but indicates a
                    // likely misconfiguration when the intent was to use the same
                    // value in both places. Warn so users can verify.
                    if (sam_inv_eff - self.inverter_efficiency).abs() > 1e-6 {
                        tracing::warn!(
                            lut_path = %path,
                            lut_sam_inv_eff = sam_inv_eff,
                            configured_inverter_efficiency = self.inverter_efficiency,
                            "PV LUT SAM inverter efficiency ({sam_inv_eff}) differs from \
                             configured inverter_efficiency ({}); \
                             AC power will be scaled by {:.4} / {sam_inv_eff} = {:.4}.",
                            self.inverter_efficiency,
                            self.inverter_efficiency,
                            self.inverter_efficiency / sam_inv_eff,
                        );
                    }
                }

                self.luts_by_surface.insert(surface_id, lut);
            }
        }

        // Invariant check: arrays must exist and have positive capacity.
        self.check_arrays()?;

        // Resolve inverter capacity default.
        // OCHRE PV.py:122 defaults inverter_capacity to capacity (1:1 DC/AC
        // ratio). HARES follows this to avoid unrealistic zero-clipping
        // behaviour when the user omits inverter_capacity_w. NREL SAM
        // documentation notes typical residential DC-to-AC ratios of 1.0–1.5;
        // EnergyPlus PVWatts v8 default is 1.1 (PVWatts.cc:88).
        let total_dc = self.total_dc_capacity();
        if self.inverter_capacity_w.is_none() {
            self.inverter_capacity_w = Some(total_dc);
        }
        let inv_cap = self.inverter_capacity_w.unwrap_or(total_dc);
        let dc_ac_ratio = total_dc / inv_cap;

        tracing::info!(
            total_dc_w = total_dc,
            inverter_capacity_w = inv_cap,
            dc_ac_ratio = format_args!("{dc_ac_ratio:.2}"),
            "PV DC/AC ratio",
        );
        // One structured init warning when the ratio sits inside the accepted
        // window but outside the typical band; callers receive it through the
        // drain_warnings channel (Dwelling::take_warnings /
        // ResolvedModel::warnings). Ratios outside the accepted window are
        // rejected by PvConfig::validate before init runs.
        if dc_ac_ratio < PV_DC_AC_RATIO_WARN_LOW || dc_ac_ratio > PV_DC_AC_RATIO_WARN_HIGH {
            let concern = if dc_ac_ratio < PV_DC_AC_RATIO_WARN_LOW {
                "the inverter is oversized relative to DC capacity"
            } else {
                "aggressive clipping may occur during high-irradiance conditions"
            };
            self.warnings.push(Warning::new(
                self.descriptor.name.as_str(),
                format!(
                    "PV DC/AC ratio {dc_ac_ratio:.2} is outside the typical band \
                     [{PV_DC_AC_RATIO_WARN_LOW}, {PV_DC_AC_RATIO_WARN_HIGH}]: {concern}."
                ),
            ));
        }

        // Observer capture: record array breakdown and inverter sizing.
        #[cfg(feature = "observe")]
        {
            let per_array_capacity: Vec<f64> = self.arrays.iter().map(|a| a.capacity_w).collect();
            let total_capacity: f64 = per_array_capacity.iter().sum();
            tracing::debug!(
                array_count = self.arrays.len(),
                total_capacity_w = total_capacity,
                ?per_array_capacity,
                dc_ac_ratio = dc_ac_ratio,
                inverter_capacity_w = inv_cap,
                "PV initialised",
            );
        }

        self.soiling_config = c.soiling.clone();
        if let Some(ref soiling_cfg) = self.soiling_config {
            let dt_s = env.time_step_secs();
            let state = soiling::SoilingState::new(soiling_cfg, dt_s);
            self.soiling_state = Some(state);
        } else {
            self.soiling_state = None;
        }

        // T-0108: When the Kimber soiling model is active, subtract the
        // PVWatts static soiling component (2% = 0.02) from
        // system_losses_fraction to prevent double-counting:
        //   1. Kimber dynamic soiling → applied as irradiance reduction
        //   2. system_losses_fraction → applied as DC derate
        // The PVWatts v5 default 14% includes a 0.98 soiling multiplier;
        // without reconciliation, both would apply simultaneously.
        let user_configured_losses = c.system_losses_fraction.is_some();
        self.effective_system_losses_fraction = if self.soiling_config.is_some() {
            let adjusted = (self.system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0);
            if user_configured_losses {
                // The user provided their own system_losses_fraction but the
                // static soiling component was auto-removed. Warn so they can
                // verify the effective value matches their intent.
                tracing::warn!(
                    configured = self.system_losses_fraction,
                    removed = PVWATTS_SOILING_COMPONENT,
                    effective = adjusted,
                    "PV system_losses_fraction reduced by PVWatts static soiling component \
                     (2%) because dynamic Kimber soiling model is active. \
                     Verify effective_system_losses_fraction matches intent.",
                );
            }
            adjusted
        } else {
            self.system_losses_fraction
        };

        // T-0423 invariant: soiling_config and soiling_state must agree.
        // Debug-build staging check: init_typed() constructs SoilingState
        // from the config above.
        #[cfg(debug_assertions)]
        {
            if self.soiling_config.is_some() && self.soiling_state.is_none() {
                panic!(
                    "PV soiling config is set but soiling state is None; \
                     config/staging mismatch — init_typed() should have \
                     constructed SoilingState from the config."
                );
            }
        }

        self.telemetry
            .set(tk::INVERTER_EFFICIENCY, self.inverter_efficiency);
        self.telemetry.set(tk::DC_POWER_KW, 0.0);
        self.telemetry.set(tk::AC_POWER_KW, 0.0);
        self.telemetry.set(tk::REACTIVE_POWER_KVAR, 0.0);
        self.telemetry
            .set(tk::CELL_TEMP_C, env.weather.outdoor_temp_c);
        self.telemetry.set(tk::IRRADIANCE_W_M2, 0.0);
        self.telemetry.set(tk::CURTAILMENT_KW, 0.0);
        self.telemetry.set(tk::INVERTER_CLIPPING_KW, 0.0);
        let init_soiling_ratio = self
            .soiling_state
            .as_ref()
            .map(|s| s.soiling_ratio())
            .unwrap_or(1.0);
        self.telemetry.set(tk::SOILING_RATIO, init_soiling_ratio);
        // Conditional internal telemetry: a channel is declared and
        // registered only while an array resolves the model that produces
        // it. The descriptor's declarations are rebuilt from the base list
        // first so a re-init never duplicates a field, and an inactive
        // channel is unregistered (never removed, which would leave a NaN
        // tombstone rejected by JSON checkpoints).
        self.descriptor.telemetry_fields = telemetry_fields();
        if self.iam_active {
            self.telemetry.insert(tk::IAM_FACTOR, 1.0);
            self.descriptor.telemetry_fields.push(TelemetryField::ratio(
                tk::IAM_FACTOR,
                "Aggregate post-IAM front plane-of-array irradiance over the pre-IAM \
                 shaded front plane-of-array irradiance",
            ));
        } else {
            self.telemetry.unregister(tk::IAM_FACTOR);
        }
        if self.bifacial_active {
            self.telemetry.insert(tk::REAR_IRRADIANCE_W_M2, 0.0);
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::flow_mean(
                    tk::REAR_IRRADIANCE_W_M2,
                    hares_types::Unit::WattPerSquareMeter,
                    "Capacity-weighted effective rear plane-of-array irradiance after rear \
                     shading, incidence-angle modifier and rear obstruction, before the \
                     bifaciality factor",
                ));
        } else {
            self.telemetry.unregister(tk::REAR_IRRADIANCE_W_M2);
        }
        self.core_output = CoreOutput::default();
        Ok(())
    }

    /// Validate that the PV model is in a consistent state.
    ///
    /// Checks that at least one array exists and every array has positive
    /// capacity. Runs in every build profile at init.
    fn check_arrays(&self) -> crate::Result<()> {
        if self.arrays.is_empty() {
            return Err(HaresError::InvariantViolation {
                check_name: "pv_has_arrays".to_string(),
                value: 0.0,
                tolerance: 0.0,
            });
        }
        for array in self.arrays.iter() {
            array.validate()?;
        }
        Ok(())
    }
}

/// Validate LUT location metadata on load.
///
/// Pushes a warning when the embedded latitude/longitude are absent (both
/// ≈ 0.0): that indicates a LUT generated without location metadata. Runs in
/// every build profile.
fn check_lut_location(lut: &PvLut, path: &str, warnings: &mut Vec<Warning>, source: &str) {
    let lut_lat = lut.latitude_deg();
    let lut_lon = lut.longitude_deg();
    if lut_lat.abs() < 1e-9 && lut_lon.abs() < 1e-9 {
        warnings.push(Warning::new(
            source,
            format!(
                "PV LUT at '{path}' is missing location metadata (lat/lon ≈ 0.0); \
                 re-generate with updated sam_pv.py adapter"
            ),
        ));
    }
}

impl Equipment for PV {
    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![hares_types::ResolvedParameter::new(
            "nameplate_w",
            self.capacity_w,
            hares_types::Unit::Watt,
        )]
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn pv_orientations(&self) -> Vec<PvOrientation> {
        // Front and opposite-facing rear orientations, in the same order
        // `PvConfig::irradiance_orientations` emits, so the surfaces the
        // assembly registered and the surfaces the live roster reconciles
        // cannot diverge.
        let mut orientations = Vec::with_capacity(self.arrays.len() * 2);
        for array in &self.arrays {
            if let Some(surface_id) = array.surface_id {
                orientations.push(PvOrientation {
                    tilt_deg: array.tilt_deg,
                    azimuth_deg: array.azimuth_deg,
                    surface_id,
                });
            }
            if let Some(surface_id) = array.rear_surface_id {
                orientations.push(PvOrientation {
                    tilt_deg: 180.0 - array.tilt_deg,
                    azimuth_deg: array_config::normalize_azimuth(array.azimuth_deg + 180.0),
                    surface_id,
                });
            }
        }
        orientations
    }

    fn pv_roof_attachments(&self) -> Vec<(u32, f64)> {
        self.roof_attachments.clone()
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        // Surface any deferred parse error from PV::new before doing full init.
        if let Some(e) = self.init_error.take() {
            return Err(e);
        }
        self.warnings.clear();
        self.init_typed(config, env)
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        if self.last_ac_power_w > 0.0 {
            OperatingMode::Standby
        } else {
            OperatingMode::Off
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        // Advance soiling model with current-timestep rainfall.
        let soiling_ratio = match (&self.soiling_config, &mut self.soiling_state) {
            (Some(cfg), Some(state)) => {
                state.step(cfg, env.weather.rainfall_m, env.time_step_secs(), false)
            }
            _ => 1.0,
        };

        // T-0423 observer: capture soiling_loss at each timestep.
        #[cfg(feature = "observe")]
        {
            let soiling_loss = 1.0 - soiling_ratio;
            if soiling_loss > 0.0 {
                tracing::debug!(
                    soiling_loss = soiling_loss,
                    soiling_ratio = soiling_ratio,
                    "PV soiling loss accumulated",
                );
            }
        }

        // The month and solar position drive every array's shading; each
        // array resolves its own factors inside the loop below.
        let month = env.current_time.month();

        // T-0108 invariant: when soiling is active, verify the soiling ratio
        // is plausible (in [0, 1], a typed error in every build). Combined
        // soiling above 35% is legitimate (heavy soiling configs), so the
        // former warn on it is deleted: the ratio is published in
        // `SOILING_RATIO` telemetry.
        if !(0.0..=1.0).contains(&soiling_ratio) {
            return Err(HaresError::InvariantViolation {
                check_name: "pv_soiling_ratio_bounds".to_string(),
                value: soiling_ratio,
                tolerance: 0.0,
            });
        }

        let mut total_dc_power_w = 0.0;
        let mut total_ac_power_w = 0.0;
        let mut total_irradiance_weighted = 0.0;
        let mut total_cell_temp_weighted = 0.0;
        let mut total_capacity_w = 0.0;
        let mut total_shading_weighted = 0.0;
        let mut total_iam_pre_weighted = 0.0;
        let mut total_iam_post_weighted = 0.0;
        let mut total_rear_weighted = 0.0;
        let mut lut_nn_fallback = false;
        #[cfg(feature = "observe")]
        let (mut any_lut_path, mut total_dc_before_losses) = (false, 0.0);

        for array in &self.arrays {
            let surface_id = array.surface_id.ok_or_else(|| {
                HaresError::Equipment(
                    "PV array is missing surface_id; call init() before step()".to_string(),
                )
            })?;
            let irr = env
                .weather
                .solar_irradiance
                .iter()
                .find(|entry| entry.surface_id == surface_id)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "PV surface_id {} not found in weather.solar_irradiance",
                        surface_id
                    ))
                })?;

            let factors = array.shading.factors(
                env.weather.solar_altitude_deg,
                env.weather.solar_azimuth_deg,
                month,
            );
            let output = self.step_one_array(env, irr, array, soiling_ratio, factors, month)?;
            if output.interp_method == Some(InterpolationMethod::NearestNeighbor) {
                lut_nn_fallback = true;
            }
            #[cfg(feature = "observe")]
            {
                if output.lut_path_active {
                    any_lut_path = true;
                }
                total_dc_before_losses += output.dc_power_kw_before_losses;
            }
            total_dc_power_w += output.dc_power_w;
            total_ac_power_w += output.ac_power_w;
            total_irradiance_weighted += output.irradiance_w_m2 * array.capacity_w;
            total_cell_temp_weighted += output.cell_temp_c * array.capacity_w;
            total_shading_weighted += output.effective_shading * array.capacity_w;
            total_iam_pre_weighted += output.front_shaded_poa_w_m2 * array.capacity_w;
            total_iam_post_weighted += output.front_iam_poa_w_m2 * array.capacity_w;
            total_rear_weighted += output.rear_poa_w_m2 * array.capacity_w;
            total_capacity_w += array.capacity_w;
        }

        // Hardware AC conversion. The part-load model converts the aggregate
        // DC once and reports the energy clipped at its AC rating; the scalar
        // path (an export cap without a model) clips per the inverter
        // capacity. The legacy path pre-clips nothing here: its clipping is
        // booked by `apply_inverter_limits` below, exactly as before, so the
        // no-active-model arithmetic stays bit-for-bit.
        let active_electrical = self.inverter_model.is_some() || self.export_limit_w.is_some();
        let (mut total_ac_power_w, mut hw_clipping_w) = if let Some(model) = &self.inverter_model {
            model.ac_from_dc(total_dc_power_w)
        } else if active_electrical {
            let inv_cap = self
                .inverter_capacity_w
                .unwrap_or_else(|| self.total_dc_capacity());
            let hw_ac_w = total_ac_power_w.min(inv_cap);
            (hw_ac_w, (total_ac_power_w - hw_ac_w).max(0.0))
        } else {
            (total_ac_power_w, 0.0)
        };
        // A part-load curve produces zero here only at or below its
        // self-consumption onset. The night-tare clamp suppresses reactive
        // delivery as well as active generation, including an explicit Q
        // command, without discarding the array's DC-side observation.
        let part_load_inverter_dark = self.inverter_model.is_some() && total_ac_power_w == 0.0;

        // Apply operator curtailment fraction, then the operator power limit
        // and the device export ceiling. A device-terminal export cap is
        // distinct from the site-level limit; both bound the AC delivery and
        // the reduction is booked as curtailment.
        if self.curtailment_fraction > 0.0 {
            total_ac_power_w *= 1.0 - self.curtailment_fraction;
        }
        let unclipped_ac_w = total_ac_power_w;
        let limit_w = match (self.power_limit_w, self.export_limit_w) {
            (Some(power), Some(export)) => Some(power.max(0.0).min(export)),
            (Some(power), None) => Some(power.max(0.0)),
            (None, Some(export)) => Some(export),
            (None, None) => None,
        };
        if let Some(limit_w) = limit_w {
            total_ac_power_w = total_ac_power_w.min(limit_w);
        }
        let curtailment_w = (unclipped_ac_w - total_ac_power_w).max(0.0);

        // IEEE 1547 anti-islanding: on a de-energized bus (utility outage
        // with no backup source) the grid-following inverter trips — no AC
        // export, no DC extraction (no MPPT load on the array), and no vars
        // (gated below). When the home is islanded on a backup source the
        // bus stays energized and the PV keeps producing alongside the
        // grid-forming source. Panel thermal/soiling states keep evolving
        // either way. See docs/outage-behavior.md.
        let mut inverter_online = env.grid.bus_energized();
        if !inverter_online {
            total_ac_power_w = 0.0;
            total_dc_power_w = 0.0;
            // The inverter delivers nothing because the bus is dead, not
            // because of its rating: book no hardware clipping for the step.
            hw_clipping_w = 0.0;
        }

        // The configured IEEE 1547 layer: the abnormal-condition trip
        // tables, the frequency-droop (frequency-Watt) function and the
        // return-to-service delay, on the bus voltage and the grid
        // frequency the inverter's terminals see. A de-energized bus is
        // the extreme under-voltage: the trip it produces is latched, and
        // the inverter re-enters service only after the enter-service
        // delay completes inside the enter-service windows (an islanded
        // bus at nominal satisfies them). The frequency-droop curtails the
        // inverter's operating point, so the array's extracted DC follows
        // the adjusted AC delivery. An unconfigured layer defers to the
        // dead-bus gate above and warns once on the first grid excursion
        // it declines to govern.
        let mut der1547_tripped = false;
        let mut der1547_reason = trip_reason::NONE;
        let mut der1547_ride_through_s = 0.0;
        let mut der1547_enter_service_s = 0.0;
        let mut der1547_fw_adj_pu = 0.0;
        match &mut self.der1547 {
            Some(controller) => {
                let outcome = controller.step(
                    env.grid.bus_voltage_pu(),
                    env.grid.frequency_hz,
                    dt.as_secs_f64(),
                    true,
                    total_ac_power_w,
                    total_ac_power_w,
                    0.0,
                )?;
                if outcome.tripped {
                    total_ac_power_w = 0.0;
                    total_dc_power_w = 0.0;
                    hw_clipping_w = 0.0;
                    inverter_online = false;
                } else if outcome.p_ref_w != total_ac_power_w {
                    // The reference governs whenever it differs from the
                    // model's own output, even when the droop's net
                    // adjustment is zero (a zero pre-disturbance anchor
                    // holds injection at zero). When the droop is inactive
                    // the layer returns the model's output bitwise, so this
                    // comparison leaves the nominal path untouched. The
                    // reference arrives inside the deliverable window (the
                    // layer caps both ramp directions at the available
                    // injection, which is this array's irradiance-capped
                    // output), so no re-clamp applies here: the battery's
                    // caller re-clamps because its temperature and
                    // charging-curve capability is invisible to the
                    // layer's operator-bound inputs, while this
                    // availability input already is the full capability.
                    total_ac_power_w = outcome.p_ref_w;
                    total_dc_power_w = self.dc_from_ac(total_ac_power_w)?;
                }
                der1547_tripped = outcome.tripped;
                der1547_reason = outcome.trip_reason;
                der1547_ride_through_s = outcome.ride_through_s;
                der1547_enter_service_s = outcome.enter_service_s;
                der1547_fw_adj_pu = outcome.fw_adj_pu;
            }
            None => {
                let v = env.grid.bus_voltage_pu();
                let f = env.grid.frequency_hz;
                let excursion = env.grid.bus_energized()
                    && Der1547Controller::excursion_present(v, f, env.grid.nominal_frequency_hz);
                if excursion && !self.der1547_unconfigured_in_excursion {
                    self.der1547_unconfigured_excursions += 1;
                    if !self.der1547_unconfigured_warned {
                        self.der1547_unconfigured_warned = true;
                        tracing::warn!(
                            pv = %self.descriptor.name,
                            bus_voltage_pu = v,
                            grid_frequency_hz = f,
                            "PV has no der_1547 trip tables configured: the \
                             IEEE 1547 voltage and frequency response layer is \
                             inactive and the inverter rides the excursion as a \
                             pinned source; configure `der_1547` to enable it"
                        );
                    }
                }
                self.der1547_unconfigured_in_excursion = excursion;
            }
        }

        // Compute ONE signed bus reactive power [kVAR] used identically for
        // the port push, CoreOutput, and telemetry (§3.14 sign convention:
        // positive = inductive/absorbing vars, negative = supplying vars).
        //
        // Control precedence (plan §1): (1) a nonzero `q_setpoint_var`
        //     (from ReactiveSetpoint or PowerSetpoint.reactive_power_var)
        //     is an absolute override, passed through as-commanded — positive
        //     = absorbing, negative = supplying; (2) else the displacement
        //     power factor (baseline `PvConfig.power_factor` or the latest
        //     PowerFactorSetpoint) produces `Q = -|P_gen| · tan(acos(pf))` —
        //     a generating inverter at pf < 1 *supplies* vars, so bus Q is
        //     negative; (3) pf = 1.0 (default) → tan_phi = 0 → Q = 0.
        // A `Some` q_setpoint (including a commanded 0.0) is an absolute
        // override; only `None` falls through to the power-factor baseline.
        // A tripped inverter (de-energized bus) produces no vars regardless
        // of any commanded setpoint.
        let (bus_q_var, q_source) = if !inverter_online || part_load_inverter_dark {
            (0.0, 0.0_f64)
        } else {
            match self.q_setpoint_var {
                Some(q) => (q, self.q_setpoint_source as f64),
                // `total_ac_power_w` is the positive generation magnitude; the
                // negative sign encodes "supplying vars to the bus."
                None => {
                    let q_pf = -total_ac_power_w * self.zip_pf.tan_phi();
                    let source = if self.power_factor < 1.0 {
                        2.0_f64
                    } else {
                        0.0_f64
                    };
                    (q_pf, source)
                }
            }
        };

        // Apply smart inverter limits (handles clipping and priority). The
        // function receives the signed bus_q and returns a magnitude-clamped
        // signed q that respects the inverter's apparent-power rating.
        let (final_p_w, final_q_var) = self.apply_inverter_limits(total_ac_power_w, bus_q_var);
        let inverter_clipping_w = hw_clipping_w + (total_ac_power_w - final_p_w).max(0.0);

        // T-0424 invariant: if an explicit ReactiveSetpoint { var: 0.0 }
        // was applied (q_setpoint_active && q_setpoint_source == 1 for
        // ReactiveSetpoint), then reactive_power_var must be 0.0 and no PF
        // override may have occurred. This guards against the original bug
        // where q_setpoint_var = 0.0 was indistinguishable from "unset".
        // Debug-build control-logic check.
        #[cfg(debug_assertions)]
        {
            // q_setpoint_source == 1 is ReactiveSetpoint.
            if self.q_setpoint_active
                && self.q_setpoint_source == 1
                && self.q_setpoint_var == Some(0.0)
                && (final_q_var - 0.0_f64).abs() >= 1e-12
            {
                return Err(HaresError::InvariantViolation {
                    check_name: "pv_reactive_setpoint_zero_q".to_string(),
                    value: final_q_var,
                    tolerance: 1e-12,
                });
            }
        }

        // Observer capture: record per-timestep inverter clipping events.
        #[cfg(feature = "observe")]
        if inverter_clipping_w > 0.0 {
            tracing::debug!(
                clipped_w = inverter_clipping_w,
                ac_power_w = final_p_w,
                "PV inverter clipping",
            );
        }

        // T-0107 observer capture: record which code path was taken and
        // the DC power before system_losses_fraction was applied. This
        // allows downstream monitoring to compute the effective derate
        // factor and detect path-specific bias.
        // T-0108: also capture soiling reconciliation state.
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                lut_path_active = any_lut_path,
                system_losses_fraction = self.system_losses_fraction,
                effective_system_losses_fraction = self.effective_system_losses_fraction,
                soiling_ratio = soiling_ratio,
                static_soiling_component_removed = self.soiling_config.is_some(),
                dc_power_kw_before_losses = total_dc_before_losses,
                total_dc_power_w = total_dc_power_w,
                "PV step completed",
            );
        }

        // Port push: active power is negated (generation subtracts from the
        // load accumulator), but reactive power is pushed signed and
        // **un-negated** so the port reactive delta equals CoreOutput and
        // telemetry (positive = absorbing, negative = supplying). The
        // debug-build `validate_port_core_electrical_consistency` check
        // requires these three channels to agree exactly.
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: (-final_p_w),
            reactive_power_var: final_q_var,
        })?;

        let mean_irradiance_w_m2 = if total_capacity_w > 0.0 {
            total_irradiance_weighted / total_capacity_w
        } else {
            0.0
        };
        let mean_cell_temp_c = if total_capacity_w > 0.0 {
            total_cell_temp_weighted / total_capacity_w
        } else {
            env.weather.outdoor_temp_c
        };

        self.last_ac_power_w = final_p_w;
        self.telemetry.set(tk::DC_POWER_KW, total_dc_power_w);
        self.telemetry.set(tk::AC_POWER_KW, final_p_w);
        self.telemetry.set(tk::REACTIVE_POWER_KVAR, final_q_var);
        self.telemetry.set(tk::CELL_TEMP_C, mean_cell_temp_c);
        self.telemetry
            .set(tk::IRRADIANCE_W_M2, mean_irradiance_w_m2);
        // With a part-load model the efficiency is the realised AC over the
        // aggregate DC; without one the scalar efficiency is reported
        // unchanged (0-ULP legacy parity).
        let efficiency_telemetry = if self.inverter_model.is_some() {
            if total_dc_power_w > 0.0 {
                final_p_w / total_dc_power_w
            } else {
                0.0
            }
        } else {
            self.inverter_efficiency
        };
        self.telemetry
            .set(tk::INVERTER_EFFICIENCY, efficiency_telemetry);
        self.telemetry.set(tk::CURTAILMENT_KW, curtailment_w);
        self.telemetry
            .set(tk::INVERTER_CLIPPING_KW, inverter_clipping_w);
        self.telemetry.set(tk::SOILING_RATIO, soiling_ratio);
        let mean_shading_factor = if total_capacity_w > 0.0 {
            total_shading_weighted / total_capacity_w
        } else {
            1.0
        };
        self.telemetry.set(tk::SHADING_FACTOR, mean_shading_factor);
        if self.iam_active {
            // Aggregate post-IAM front POA over the pre-IAM shaded front POA;
            // 1.0 when the denominator is zero (night, or a fully shaded
            // array).
            let iam_factor = if total_iam_pre_weighted > 0.0 {
                total_iam_post_weighted / total_iam_pre_weighted
            } else {
                1.0
            };
            self.telemetry.set(tk::IAM_FACTOR, iam_factor);
        }
        if self.bifacial_active {
            let mean_rear_irradiance_w_m2 = if total_capacity_w > 0.0 {
                total_rear_weighted / total_capacity_w
            } else {
                0.0
            };
            self.telemetry
                .set(tk::REAR_IRRADIANCE_W_M2, mean_rear_irradiance_w_m2);
        }
        self.telemetry.set(tk::Q_SOURCE, q_source);
        self.telemetry
            .set(tk::PV_LUT_INTERP_METHOD, f64::from(lut_nn_fallback));
        self.telemetry
            .set(tk::DER1547_TRIPPED, f64::from(der1547_tripped));
        self.telemetry
            .set(tk::DER1547_TRIP_REASON, f64::from(der1547_reason));
        self.telemetry
            .set(tk::DER1547_RIDE_THROUGH_S, der1547_ride_through_s);
        self.telemetry
            .set(tk::DER1547_ENTER_SERVICE_S, der1547_enter_service_s);
        self.telemetry.set(tk::DER1547_FW_ADJ_PU, der1547_fw_adj_pu);
        self.telemetry.set(
            tk::DER1547_UNCONFIGURED_EXCURSIONS,
            f64::from(self.der1547_unconfigured_excursions),
        );
        if lut_nn_fallback {
            let prev = self
                .telemetry
                .get(tk::PV_LUT_NN_FALLBACK_COUNT)
                .unwrap_or(0.0);
            self.telemetry.set(tk::PV_LUT_NN_FALLBACK_COUNT, prev + 1.0);
        }
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Generation(final_p_w.max(0.0))),
                reactive_power_var: Some(final_q_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        // Live runtime state: `zip_pf` carries the current effective
        // displacement power factor (config baseline, later mutated by
        // PowerFactorSetpoint) — exactly the ZIP the baseline Q path uses.
        // Real power is the PV model's DC/AC conversion, never ZIP-scaled,
        // so the resolved regime is reactive-only.
        Some(ResolvedZip::reactive_only(self.zip_pf))
    }

    fn checkpoint_version() -> u32 {
        // v3: added q_setpoint_active flag for mutual exclusivity between
        //     explicit Q commands and the PF baseline (T-0424).
        // v4: added q_setpoint_source so the derived Q-source telemetry field
        //     survives a checkpoint restore onto already-stepped equipment
        //     (T-0424 review). Persisting q_setpoint_active without its source
        //     left a stale live source after load_state.
        // v5: added the IEEE 1547 layer's run state (der_1547 trip timers,
        //     trip latch, enter-service accumulation, frequency-droop
        //     latch) and the unconfigured layer's excursion counter and
        //     warn latch.
        // v6: dropped the static shading model; shading is immutable init
        //     configuration resolved per array, like the array list and the
        //     1547 settings.
        6
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &PvCheckpoint {
                power_limit_w: self.power_limit_w,
                curtailment_fraction: self.curtailment_fraction,
                q_setpoint_var: self.q_setpoint_var,
                inverter_priority: self.inverter_priority,
                power_factor: self.power_factor,
                soiling_config: self.soiling_config.clone(),
                soiling_state: self.soiling_state.clone(),
                q_setpoint_active: self.q_setpoint_active,
                q_setpoint_source: self.q_setpoint_source,
                der1547_state: self
                    .der1547
                    .as_ref()
                    .map(|c| c.state().clone())
                    .unwrap_or_default(),
                der1547_unconfigured_excursions: self.der1547_unconfigured_excursions,
                der1547_unconfigured_warned: self.der1547_unconfigured_warned,
                der1547_unconfigured_in_excursion: self.der1547_unconfigured_in_excursion,
            },
            Self::checkpoint_version(),
            "PV",
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: PvCheckpoint = load_versioned(
            state,
            Self::checkpoint_version(),
            "PV",
            self.descriptor().id,
        )?;
        self.power_limit_w = decoded.power_limit_w;
        self.curtailment_fraction = decoded.curtailment_fraction;
        self.q_setpoint_var = decoded.q_setpoint_var;
        self.inverter_priority = decoded.inverter_priority;
        self.power_factor = decoded.power_factor;
        // Re-derive the cached ZIP from the restored power factor. Without
        // this, a PowerFactorSetpoint applied before the checkpoint would be
        // silently dropped: step() computes baseline Q from `zip_pf`, which
        // init() derived from the *config* power factor.
        self.zip_pf = ZipLoad::reactive_only(0.0, 0.0, 1.0, self.power_factor);
        self.soiling_config = decoded.soiling_config;
        self.soiling_state = decoded.soiling_state;
        self.q_setpoint_active = decoded.q_setpoint_active;
        // Restore the source unconditionally, mirroring every other field:
        // load_state runs on already-live, already-stepped equipment
        // (Dwelling::load_checkpoint), so any live value must be fully
        // overwritten by the checkpoint. `q_setpoint_source` is kept in sync
        // with `q_setpoint_active` at every write site, so the checkpoint's
        // paired values are authoritative.
        self.q_setpoint_source = decoded.q_setpoint_source;
        // Recompute effective losses: soiling_config may have been restored
        // from a checkpoint where the Kimber model was active, and
        // init_typed() computed the default (no-soiling) value before
        // load_state() was called.
        self.effective_system_losses_fraction = if self.soiling_config.is_some() {
            (self.system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0)
        } else {
            self.system_losses_fraction
        };
        // The IEEE 1547 layer's run state: restored into the live
        // controller when the layer is configured (init_typed built it
        // from the config before load_state ran).
        self.der1547_unconfigured_excursions = decoded.der1547_unconfigured_excursions;
        self.der1547_unconfigured_warned = decoded.der1547_unconfigured_warned;
        self.der1547_unconfigured_in_excursion = decoded.der1547_unconfigured_in_excursion;
        if let Some(controller) = &mut self.der1547 {
            controller.restore_state(decoded.der1547_state);
        }
        self.core_output = CoreOutput {
            flows: CoreFlows {
                // PV generation depends on live irradiance and environmental
                // conditions (cell temperature, DC power curves) that are
                // not stored in PvCheckpoint, so the restore-instant
                // output publishes the zero-flow truth rather than a
                // reconstructed generation. `CoreOutput::default()` (all
                // fields `None`) violates the capability-presence rules
                // for the declared ELECTRIC/REACTIVE capabilities — the
                // restore contract is that a checkpoint restores a state
                // `validate_core_contract` accepts. The next step
                // recomputes generation from live irradiance.
                electric_w: Some(ElectricPower::Generation(0.0)),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::PowerLimit { max_power_w, .. } => {
                if !max_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "PV PowerLimit max_power_w must be finite".to_string(),
                    ));
                }
                self.power_limit_w = Some((*max_power_w).max(0.0));
                Ok(())
            }
            ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                ..
            } => {
                // The signal is W and VAR (SI); read with no conversion.
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "PV PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                // OCHRE semantics: p_set_point = max(max_generation, p_set) where
                // max_generation is negative (generation convention). In HARES'
                // positive-generation convention, active_power_w is an upper bound
                // on AC output -- store it in power_limit_w.
                self.power_limit_w = Some(active_power_w.max(0.0));
                if let Some(q) = reactive_power_var {
                    if !q.is_finite() {
                        return Err(HaresError::Control(
                            "PV PowerSetpoint reactive_power_var must be finite".to_string(),
                        ));
                    }
                    self.q_setpoint_var = Some(*q);
                    self.q_setpoint_active = true;
                    self.q_setpoint_source = 3; // power_setpoint
                }
                Ok(())
            }
            ControlSignal::CurtailmentPercent { percent } => {
                if !percent.is_finite() || *percent < 0.0 || *percent > 100.0 {
                    return Err(HaresError::Control(
                        "PV CurtailmentPercent must be in [0, 100]".to_string(),
                    ));
                }
                self.curtailment_fraction = *percent / 100.0;
                Ok(())
            }
            ControlSignal::ReactiveSetpoint { var } => {
                if !var.is_finite() {
                    return Err(HaresError::Control(
                        "PV ReactiveSetpoint var must be finite".to_string(),
                    ));
                }
                self.q_setpoint_var = Some(*var);
                self.q_setpoint_active = true;
                self.q_setpoint_source = 1; // reactive_setpoint
                Ok(())
            }
            ControlSignal::PowerFactorSetpoint { power_factor } => {
                if !power_factor.is_finite() || *power_factor <= 0.0 || *power_factor > 1.0 {
                    return Err(HaresError::Control(
                        "PV PowerFactorSetpoint must be in (0, 1]".to_string(),
                    ));
                }
                // HARES PowerFactorSetpoint keeps the (0, 1] *magnitude*
                // semantics validated in `hares_types::control_signal`
                // (`[0, 1]`, further restricted to `(0, 1]` here). The sign of
                // the resulting reactive power follows the supplying convention
                // adopted in §3.14 of the implementation plan: a generating PV
                // at pf < 1 *supplies* vars, so bus Q = -|P| · tan(acos(pf))
                // (negative). This differs from OCHRE `PV.py:194-196`, which
                // encodes the gen-P/consume-Q case via a *negative* signed pf.
                // HARES uses an unsigned PF here and reserves
                // [`ControlSignal::ReactiveSetpoint`] (positive = absorbing)
                // for commanding var *absorption*. The validation is not
                // changed — only the produced sign is now consistent with the
                // rest of HARES.
                self.power_factor = *power_factor;
                self.zip_pf = ZipLoad::reactive_only(0.0, 0.0, 1.0, *power_factor);
                self.q_setpoint_var = None;
                self.q_setpoint_active = false;
                self.q_setpoint_source = 0;
                Ok(())
            }
            ControlSignal::InverterPriorityMode { priority } => {
                self.inverter_priority = *priority;
                Ok(())
            }
            _ => Err(HaresError::Control(format!(
                "PV does not handle control signal: {signal:?}"
            ))),
        }
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register("PV", Box::new(|config| Box::new(PV::new(config))));
}

fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(
            tk::DC_POWER_KW,
            "Total PV DC output power before inverter efficiency and curtailment",
        ),
        TelemetryField::power_kw(
            tk::AC_POWER_KW,
            "Total PV AC output power after inverter efficiency and curtailment",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Signed bus reactive power (positive = inductive/absorbing, \
                negative = supplying). Baseline: -|P|·tan(acos(pf)) at the configured \
                displacement power factor; override: commanded ReactiveSetpoint /
                PowerSetpoint.reactive_power_var, passed through as-commanded.",
        ),
        TelemetryField::temp_c(
            tk::CELL_TEMP_C,
            "Capacity-weighted average PV cell temperature",
        ),
        TelemetryField::flow_mean(
            tk::IRRADIANCE_W_M2,
            hares_types::Unit::WattPerSquareMeter,
            "Capacity-weighted effective electrical plane-of-array irradiance, including \
             optical modifiers, front soiling and bifaciality-weighted rear irradiance",
        ),
        TelemetryField::ratio(
            tk::INVERTER_EFFICIENCY,
            "Configured scalar efficiency, or realised AC/DC ratio with a part-load model",
        ),
        TelemetryField::power_kw(
            tk::CURTAILMENT_KW,
            "Power curtailed by the active power limit or device export limit",
        ),
        TelemetryField::power_kw(
            tk::INVERTER_CLIPPING_KW,
            "Power lost to inverter AC capacity clipping (DC/AC ratio > 1)",
        ),
        TelemetryField::ratio(
            tk::SOILING_RATIO,
            "PV soiling ratio (1.0 = clean, < 1.0 = soiled). Kimber model.",
        ),
        TelemetryField::ratio(
            tk::SHADING_FACTOR,
            "Capacity-weighted POA shading factor (1.0 = unshaded, 0.0 = fully shaded)",
        ),
        TelemetryField::code_code(
            tk::PV_LUT_INTERP_METHOD,
            &["multilinear", "nearest"],
            "PV LUT interpolation method: 0.0 = multilinear, 1.0 = nearest-neighbor",
        ),
        TelemetryField::running_total(
            tk::PV_LUT_NN_FALLBACK_COUNT,
            hares_types::Unit::Count,
            "Cumulative count of nearest-neighbor fallbacks in PV LUT interpolation",
        ),
        TelemetryField::code_code(
            tk::Q_SOURCE,
            &[
                "none",
                "reactive_setpoint",
                "power_factor",
                "power_setpoint",
            ],
            "Reactive-power source: 0.0 = none, 1.0 = reactive_setpoint, \
                 2.0 = power_factor, 3.0 = power_setpoint",
        ),
        TelemetryField::code_code(
            tk::DER1547_TRIPPED,
            &["online", "tripped"],
            "IEEE 1547 trip state: 0.0 = online, 1.0 = tripped (cease to \
                 energize). Always 0.0 when no `der_1547` block is configured.",
        ),
        TelemetryField::code_code(
            tk::DER1547_TRIP_REASON,
            crate::der1547::trip_reason::LABELS.as_slice(),
            crate::der1547::trip_reason::DESCRIPTION,
        ),
        TelemetryField::flow_mean(
            tk::DER1547_RIDE_THROUGH_S,
            hares_types::Unit::Second,
            "Seconds accumulated in the governing IEEE 1547 trip band this \
                 disturbance (the clearing-time window's position)",
        ),
        TelemetryField::flow_mean(
            tk::DER1547_ENTER_SERVICE_S,
            hares_types::Unit::Second,
            "Seconds accumulated inside the IEEE 1547 enter-service windows \
                 while tripped (the return-to-service delay's position)",
        ),
        TelemetryField::ratio(
            tk::DER1547_FW_ADJ_PU,
            "The IEEE 1547 frequency-droop adjustment, per unit of the \
                 inverter's active-power rating (negative = curtailed)",
        ),
        TelemetryField::running_total(
            tk::DER1547_UNCONFIGURED_EXCURSIONS,
            hares_types::Unit::Count,
            "Grid excursions seen while no der_1547 tables were configured",
        ),
    ]
}

#[cfg(test)]
#[path = "../../../../tests/support/temp_file.rs"]
mod temp_file;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use arrow::array::Float64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use chrono::{FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, ElectricPower, EnvironmentState, GridState, InverterPriority, PortSlots,
        SurfaceIrradiance, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
        validate_port_core_electrical_consistency,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    use super::lut::{InterpolationMethod, PvLut};
    use super::{
        ArrayType, DEFAULT_GAMMA_PER_C, DEFAULT_INVERTER_EFFICIENCY, DEFAULT_NOCT_C,
        DEFAULT_POWER_FACTOR, DEFAULT_SYSTEM_LOSSES_FRACTION, Equipment, EquipmentConfig,
        ModuleType, NOCT_REFERENCE_IRRADIANCE_W_M2, NOCT_REFERENCE_TEMP_C, PV,
        PVWATTS_SOILING_COMPONENT, PvArray, PvArraySpec, PvBifacialConfig, PvConfig, PvIamConfig,
        PvInverterModelConfig, PvShadingConfig, ResolvedBifacial, ResolvedIam, ResolvedShading,
        ResolvedZip, ShadingFactors, cell_temperature_noct_wind, surface_id_for_orientation,
    };
    use crate::der1547::Der1547Settings;

    fn env_with_surfaces(
        surfaces: Vec<SurfaceIrradiance>,
        outdoor_temp_c: f64,
    ) -> EnvironmentState {
        env_with_surfaces_full(surfaces, outdoor_temp_c, 2.0)
    }

    fn env_with_surfaces_full(
        surfaces: Vec<SurfaceIrradiance>,
        outdoor_temp_c: f64,
        wind_speed_m_s: f64,
    ) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 250.0,
            }],
            weather: WeatherState {
                outdoor_temp_c,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s,
                wind_dir_deg: 180.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: surfaces,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn base_pv_typed_config() -> PvConfig {
        PvConfig {
            equipment_id: Some(29),
            zone_id: None,
            capacity_w: 5000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            attached_boundary_id: None,
            module_type: None,
            noct_c: Some(DEFAULT_NOCT_C),
            array_type: None,
            system_losses_fraction: Some(DEFAULT_SYSTEM_LOSSES_FRACTION),
            inverter_efficiency: Some(0.96),
            inverter_capacity_w: None,
            power_factor: Some(DEFAULT_POWER_FACTOR),
            surface_resolution_deg: Some(5.0),
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: None,
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        }
    }

    fn config_single() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "PV South".to_string(),
            "PV".to_string(),
            base_pv_typed_config(),
        )
        .unwrap()
    }

    fn config_single_with_losses(system_losses_fraction: f64) -> EquipmentConfig {
        let mut cfg = base_pv_typed_config();
        cfg.system_losses_fraction = Some(system_losses_fraction);
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap()
    }

    fn approx_eq(a: f64, b: f64) {
        // W-world comparisons: 1e-6 absolute is the kW-era 1e-9.
        assert!((a - b).abs() < 1e-6, "left={a}, right={b}");
    }

    fn temp_lut_path(prefix: &str, ext: &str) -> (tempfile::TempDir, PathBuf) {
        super::temp_file::temp_file(&format!("{prefix}.{ext}"))
    }

    fn write_pv_lut_csv(path: &Path, ac_power_kw: f64) {
        let contents = format!(
            "solar_zenith_deg,solar_azimuth_deg,ghi,dni,dhi,temp_c,ac_power_kw\n\
             30,180,0,0,0,25,{ac_power_kw}\n"
        );
        std::fs::write(path, contents).expect("write pv csv lut");
    }

    fn write_pv_lut_parquet(path: &Path, ac_power_kw: f64) {
        let schema = std::sync::Arc::new(Schema::new(vec![
            Field::new("solar_zenith_deg", DataType::Float64, false),
            Field::new("solar_azimuth_deg", DataType::Float64, false),
            Field::new("ghi", DataType::Float64, false),
            Field::new("dni", DataType::Float64, false),
            Field::new("dhi", DataType::Float64, false),
            Field::new("temp_c", DataType::Float64, false),
            Field::new("ac_power_kw", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                std::sync::Arc::new(Float64Array::from(vec![30.0])),
                std::sync::Arc::new(Float64Array::from(vec![180.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![25.0])),
                std::sync::Arc::new(Float64Array::from(vec![ac_power_kw])),
            ],
        )
        .expect("record batch");
        let file = std::fs::File::create(path).expect("create pv parquet lut");
        let mut writer = ArrowWriter::try_new(file, schema, None).expect("arrow writer");
        writer.write(&batch).expect("write parquet batch");
        writer.close().expect("close parquet writer");
    }

    /// Write a Parquet LUT with embedded SAM metadata (inv_eff, losses).
    fn write_pv_lut_parquet_with_meta(
        path: &Path,
        ac_power_kw: f64,
        sam_inv_eff: f64,
        sam_losses: f64,
    ) {
        let schema = std::sync::Arc::new(Schema::new(vec![
            Field::new("solar_zenith_deg", DataType::Float64, false),
            Field::new("solar_azimuth_deg", DataType::Float64, false),
            Field::new("ghi", DataType::Float64, false),
            Field::new("dni", DataType::Float64, false),
            Field::new("dhi", DataType::Float64, false),
            Field::new("temp_c", DataType::Float64, false),
            Field::new("ac_power_kw", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                std::sync::Arc::new(Float64Array::from(vec![30.0])),
                std::sync::Arc::new(Float64Array::from(vec![180.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![25.0])),
                std::sync::Arc::new(Float64Array::from(vec![ac_power_kw])),
            ],
        )
        .expect("record batch");
        let file = std::fs::File::create(path).expect("create pv parquet lut");
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![
                KeyValue::new(
                    "harvest_lut_sam_inv_eff".to_string(),
                    format!("{}", sam_inv_eff),
                ),
                KeyValue::new(
                    "harvest_lut_sam_losses".to_string(),
                    format!("{}", sam_losses),
                ),
            ]))
            .build();
        let mut writer = ArrowWriter::try_new(file, schema, Some(props)).expect("arrow writer");
        writer.write(&batch).expect("write parquet batch");
        writer.close().expect("close parquet writer");
    }

    #[test]
    fn descriptor_and_contract_match_ticket() {
        let pv = PV::new(config_single());
        assert_eq!(pv.descriptor().end_use, hares_types::EndUse::PV);
        assert_eq!(
            pv.descriptor().stage,
            hares_types::ExecutionStage::Independent
        );
        assert!(
            pv.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::POWER_LIMIT)
        );
        assert_eq!(pv.ports().len(), 1);
        assert_eq!(pv.ports()[0].port_type, hares_types::PortType::Electrical);
        assert!(
            pv.descriptor()
                .telemetry_fields
                .iter()
                .any(|f| f.name == tk::CURTAILMENT_KW)
        );
    }

    #[test]
    fn init_requires_matching_surface_id() {
        let mut pv = PV::new(config_single());
        let env = env_with_surfaces(vec![], 25.0);
        let err = pv.init(&config_single(), &env).unwrap_err();
        assert!(err.to_string().contains("no matching SurfaceIrradiance"));
    }

    /// Before, a missing tilt silently became 30°.
    #[test]
    fn init_without_a_tilt_is_a_missing_input() {
        let mut cfg = base_pv_typed_config();
        cfg.tilt_deg = None;
        let config =
            EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
        let mut pv = PV::new(config.clone());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        assert!(matches!(
            pv.init(&config, &env).unwrap_err(),
            hares_types::HaresError::MissingInput { ref field, .. } if field == "tilt_deg"
        ));
    }

    #[test]
    fn zero_irradiance_outputs_zero_power() {
        let mut pv = PV::new(config_single());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        pv.init(&config_single(), &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        approx_eq(pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(-1.0), 0.0);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0), 0.0);
        approx_eq(ports.electrical.generation_power_w, 0.0);
    }

    /// IEEE 1547 anti-islanding: on a de-energized bus the inverter trips —
    /// no AC export, no DC extraction, no vars (even against a commanded
    /// q-setpoint). An islanded home (backup source holding the bus at
    /// nominal) keeps producing; production resumes on restoration.
    #[test]
    fn grid_outage_trips_inverter_and_islanded_home_keeps_producing() {
        let mut pv = PV::new(config_single());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single(), &env_nominal).unwrap();

        // Baseline: sunny → produces.
        let mut ports = PortSlots::default();
        pv.step(&env_nominal, Duration::from_secs(60), &mut ports)
            .unwrap();
        let baseline_gen_w = -ports.electrical.generation_power_w;
        assert!(baseline_gen_w > 0.0, "baseline PV production");

        // Utility outage, no backup: inverter trips despite full sun and a
        // commanded q-setpoint.
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1000.0 })
            .unwrap();
        let mut env_outage = env_with_surfaces(sunny.clone(), 25.0);
        env_outage.grid.voltage_pu = 0.0;
        ports.zero();
        pv.step(&env_outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.generation_power_w, 0.0);
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::DC_POWER_KW), Some(0.0));
        assert_eq!(
            pv.update_control(&env_outage),
            hares_types::OperatingMode::Off
        );

        // Islanded: bus held at nominal by a backup source → the inverter
        // stays online and produces alongside the grid-forming source.
        let mut env_islanded = env_with_surfaces(sunny.clone(), 25.0);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        ports.zero();
        pv.step(&env_islanded, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            -ports.electrical.generation_power_w > 0.0,
            "islanded PV keeps producing"
        );

        // Restoration: production resumes.
        ports.zero();
        pv.step(&env_nominal, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!((-ports.electrical.generation_power_w - baseline_gen_w).abs() < 1e-6);
    }

    // -- The IEEE 1547 response layer (der_1547). --

    fn config_single_with_der1547(settings: Der1547Settings) -> EquipmentConfig {
        let mut cfg = base_pv_typed_config();
        cfg.der_1547 = Some(settings);
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap()
    }

    fn cat2_settings() -> Der1547Settings {
        Der1547Settings {
            category: crate::der1547::Der1547Category::CatII,
            overrides: None,
        }
    }

    /// A pre-1547 PV checkpoint (format v4, before the layer's state
    /// existed) is refused with the typed version-mismatch error naming
    /// both versions: the layer's state is checkpointed, never re-derived
    /// from a save that predates it.
    #[test]
    fn a_pre_der1547_checkpoint_is_refused_not_migrated() {
        let config = config_single_with_der1547(cat2_settings());
        let mut pv = PV::new(config.clone());
        let mut blob = pv.save_state().expect("the state saves");
        blob[..4].copy_from_slice(&4u32.to_le_bytes());
        let err = pv.load_state(&blob).expect_err("a v4 blob is refused");
        let msg = err.to_string();
        assert!(msg.contains("blob=4"), "{msg}");
        assert!(
            msg.contains(&format!("expected={}", PV::checkpoint_version())),
            "{msg}"
        );
    }

    /// The droop reference governs whenever it differs from the model's own
    /// output, even when the pre-disturbance anchor is zero: a PV whose
    /// output was zero on the step the deadband was crossed (heavy cloud)
    /// and rises while the excursion holds stays at the reference the zero
    /// anchor floored at zero injection, rather than exporting the new
    /// irradiance's output into an over-frequency grid.
    #[test]
    fn a_zero_anchor_excursion_holds_the_reference_as_the_output_rises() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let dark = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        pv.init(
            &config_single_with_der1547(cat2_settings()),
            &env_with_surfaces(dark.clone(), 25.0),
        )
        .unwrap();

        // The deadband crossing finds a zero-output array: the anchor is
        // 0 pu and the 0.5 Hz ramp floors at zero injection.
        let mut hi_f_dark = env_with_surfaces(dark, 25.0);
        hi_f_dark.grid.frequency_hz = 60.536;
        let mut ports = PortSlots::default();
        pv.step(&hi_f_dark, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.generation_power_w, 0.0);
        assert_eq!(pv.telemetry().get(tk::DER1547_FW_ADJ_PU), Some(0.0));

        // The irradiance returns while the excursion holds: the latched
        // zero anchor's reference is still zero injection.
        let mut hi_f_sunny = env_with_surfaces(sunny, 25.0);
        hi_f_sunny.grid.frequency_hz = 60.536;
        ports.zero();
        pv.step(&hi_f_sunny, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(
            ports.electrical.generation_power_w, 0.0,
            "the held zero anchor's reference is zero injection"
        );
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::DER1547_FW_ADJ_PU), Some(0.0));
    }

    /// The brownout round's F8 defect witness: a sustained 0.6 pu sag sits
    /// inside UV1's band (0.45 <= V < 0.70); the Category II default
    /// clearing time is 10 s (IEEE 1547-2018 voltage shall-trip defaults,
    /// NERC Table 1.2 / MISO Table 3), so a 900 s timestep reaches it and
    /// the inverter is tripped for the step: no AC export, no DC
    /// extraction, no vars. The pre-1547 model left the inverter at full
    /// bitwise output through the sag; the unconfigured witness below
    /// pins that pre-1547 contract.
    #[test]
    fn witness_der1547_configured_pv_trips_on_a_sustained_06pu_sag() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        let baseline_w = -ports.electrical.generation_power_w;
        assert!(baseline_w > 0.0, "the sunny baseline produces");

        let mut sag = env_with_surfaces(sunny.clone(), 25.0);
        sag.grid.voltage_pu = 0.6;
        ports.zero();
        pv.step(&sag, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.generation_power_w, 0.0,
            "the 0.6 pu sag trips the configured inverter (UV1: 10 s window)"
        );
        assert_eq!(ports.electrical.reactive_power_var, 0.0, "no vars tripped");
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::DC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert_eq!(
            pv.telemetry().get(tk::DER1547_TRIP_REASON),
            Some(2.0),
            "UV1 is the fired condition"
        );
        assert_eq!(
            pv.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            Some(10.0),
            "the accumulator caps at the 10 s window"
        );
        assert_eq!(
            pv.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
            Some(0.0)
        );
    }

    /// The six IEEE 1547 channels publish under the consumer's exact names.
    /// The strings are the shipped contract (a reader keys on them; a
    /// rename is a silent break), so each is read here by its literal name
    /// with a value only that channel produces: the droop's ramp, the
    /// trip's state, reason and firing window, the enter-service clock of
    /// a latched inverter, and the unconfigured excursion count.
    #[test]
    fn the_six_der1547_channels_publish_under_their_contract_names() {
        // A 10 000 s enter-service delay (the operator surface admits it)
        // holds the latch across the restored step, so the clock's
        // published value is that step's own 900 s rather than zero.
        let settings = Der1547Settings {
            category: crate::der1547::Der1547Category::CatII,
            overrides: Some(crate::der1547::Der1547Overrides {
                es_delay_s: Some(10_000.0),
                ..Default::default()
            }),
        };
        let config = config_single_with_der1547(settings);
        let mut pv = PV::new(config.clone());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config, &env_nominal).unwrap();

        // 60.536 Hz is 0.5 Hz beyond the 60.036 Hz edge: the ramp sheds
        // 1/6 pu, and the adjustment's own channel carries it.
        let mut hi_f = env_with_surfaces(sunny.clone(), 25.0);
        hi_f.grid.frequency_hz = 60.536;
        let mut ports = PortSlots::default();
        pv.step(&hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            pv.telemetry().get("der1547_fw_adj_pu").unwrap_or(0.0) < -1e-6,
            "the droop's adjustment rides its own channel"
        );

        // The 0.6 pu sag reaches UV1's 10 s window: the trip and its
        // window channels.
        let mut sag = env_with_surfaces(sunny.clone(), 25.0);
        sag.grid.voltage_pu = 0.6;
        ports.zero();
        pv.step(&sag, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(pv.telemetry().get("der1547_tripped"), Some(1.0));
        assert_eq!(pv.telemetry().get("der1547_trip_reason"), Some(2.0));
        assert_eq!(pv.telemetry().get("der1547_ride_through_s"), Some(10.0));

        // The restored bus is inside the enter-service windows: the clock
        // accrues the step and the latch holds.
        let restored = env_with_surfaces(sunny, 25.0);
        ports.zero();
        pv.step(&restored, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(
            pv.telemetry().get("der1547_enter_service_s"),
            Some(900.0),
            "the latched inverter's clock rides its own channel"
        );
        assert_eq!(pv.telemetry().get("der1547_tripped"), Some(1.0));
        assert_eq!(
            pv.telemetry().get("der1547_unconfigured_excursions"),
            Some(0.0),
            "the configured layer counts no excursion"
        );
    }

    /// The ride-through window honored at a timestep finer than the
    /// clearing time: 5 s steps at 0.6 pu accumulate 5 s of UV1's 10 s
    /// window on the first step (the inverter keeps producing), and the
    /// second step reaches the window's boundary and trips.
    #[test]
    fn witness_der1547_ride_through_window_holds_to_its_boundary() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        let mut sag = env_with_surfaces(sunny, 25.0);
        sag.grid.voltage_pu = 0.6;
        let mut ports = PortSlots::default();
        pv.step(&sag, Duration::from_secs(5), &mut ports).unwrap();
        let riding_w = -ports.electrical.generation_power_w;
        assert!(
            riding_w > 0.0,
            "5 s inside the 10 s ride-through window keeps producing"
        );
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
        assert_eq!(
            pv.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            Some(5.0),
            "the window's position is published"
        );
        ports.zero();
        pv.step(&sag, Duration::from_secs(5), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.generation_power_w, 0.0,
            "the accumulated 10 s reaches the window: tripped"
        );
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    }

    /// The frequency-droop shape at an over-frequency excursion: 60.536 Hz
    /// is 0.5 Hz beyond the 60.036 Hz deadband edge; the 5 percent droop
    /// slope is 1/(60 x 0.05) = 1/3 pu of the rating per Hz, so the
    /// reference is p_pre - (0.5 / 3) pu = p_pre - 1/6 pu. The rating is
    /// capacity x inverter efficiency = 4800 W, so the step sheds exactly
    /// 800 W from the pre-disturbance output. 60.036 Hz itself (the edge)
    /// adjusts nothing.
    #[test]
    fn witness_der1547_over_frequency_droop_sheds_linearly_beyond_the_deadband() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        let baseline_w = -ports.electrical.generation_power_w;

        let mut hi_f = env_with_surfaces(sunny.clone(), 25.0);
        hi_f.grid.frequency_hz = 60.536;
        ports.zero();
        pv.step(&hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        let shed_w = -ports.electrical.generation_power_w;
        let expected_w = baseline_w - 800.0;
        assert!(
            (shed_w - expected_w).abs() < 1e-6,
            "the droop sheds 1/6 pu of the 4800 W rating: expected \
             {expected_w} W, got {shed_w} W (baseline {baseline_w} W)"
        );
        assert!(
            (pv.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(0.0) + 1.0 / 6.0).abs() < 1e-9
        );

        // At the deadband edge: no adjustment, bitwise the baseline.
        let mut edge = env_with_surfaces(sunny, 25.0);
        edge.grid.frequency_hz = 60.0 + 0.036;
        ports.zero();
        pv.step(&edge, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(
            -ports.electrical.generation_power_w, baseline_w,
            "60.036 Hz is the deadband edge: no droop"
        );
    }

    /// The composed output's capability face: the droop's reference is a
    /// power command, and the array's available output governs its
    /// delivery the same way the pack's clamp governs the battery's. A
    /// held over-frequency excursion latches its anchor at the crossing
    /// step's output; when the irradiance falls inside the excursion, the
    /// reference computed from the stale anchor exceeds what the array
    /// can deliver, and the composed output must be the sky's
    /// deliverable, not the stale ask. 60.536 Hz sheds 1/6 pu of the
    /// 4800 W rating (800 W) from the anchor; the dimmed sky (a quarter
    /// of the irradiance) delivers roughly a quarter of the sunny output,
    /// far below the ask.
    #[test]
    fn witness_der1547_pv_droop_reference_never_exceeds_the_available_irradiance() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let dim = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 200.0,
            diffuse_w_m2: 25.0,
            reflected_w_m2: 5.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        let mut hi_f = env_with_surfaces(sunny, 25.0);
        hi_f.grid.frequency_hz = 60.536;
        let mut dim_hi_f = env_with_surfaces(dim, 25.0);
        dim_hi_f.grid.frequency_hz = 60.536;

        // The capability probe: the same model without the layer, ridden
        // through the same weather, is the dim sky's own deliverable. The
        // array's state is the weather's (the NOCT cell temperature and
        // the shading are per-step computations from the environment),
        // so the probe's dim step is the subject's dim-step availability.
        let probe_config = config_single();
        let mut probe = PV::new(probe_config.clone());
        probe.init(&probe_config, &env_nominal).unwrap();
        let mut ports = PortSlots::default();
        probe
            .step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        ports.zero();
        probe
            .step(&hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        ports.zero();
        probe
            .step(&dim_hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        let sky_available_w = -ports.electrical.generation_power_w;
        assert!(
            sky_available_w > 0.0,
            "precondition: the dim sky still delivers, got {sky_available_w} W"
        );

        // The subject: the same weather, the excursion held across the
        // sky's fall. The crossing step's shed is the shape pin's 800 W.
        let config = config_single_with_der1547(cat2_settings());
        let mut pv = PV::new(config.clone());
        pv.init(&config, &env_nominal).unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        let baseline_w = -ports.electrical.generation_power_w;
        ports.zero();
        pv.step(&hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        let held_w = -ports.electrical.generation_power_w;
        assert!(
            (held_w - (baseline_w - 800.0)).abs() < 1e-6,
            "the crossing step sheds 1/6 pu of the 4800 W rating: expected \
             {} W, got {held_w} W",
            baseline_w - 800.0
        );
        assert!(
            held_w > sky_available_w,
            "precondition: the stale anchor's ask {held_w} W must exceed the \
             dim sky's deliverable {sky_available_w} W for the capability \
             face to bind"
        );
        ports.zero();
        pv.step(&dim_hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        let composed_w = -ports.electrical.generation_power_w;
        assert!(
            composed_w <= sky_available_w,
            "the held excursion's composed output must not exceed the \
             array's available output: composed {composed_w} W against \
             {sky_available_w} W of available irradiance"
        );
    }

    /// The reconnection delay's pin: after a trip, the inverter stays
    /// offline until the bus has held the enter-service windows (0.917 to
    /// 1.05 pu, 59.5 to 60.1 Hz: IEEE 1547-2018 clause 4.10.2/4.10.3
    /// defaults) for the 300 s delay. At 60 s steps the fifth restored
    /// step completes the delay; the pre-1547 model produced on the first
    /// restored step.
    #[test]
    fn witness_der1547_reconnection_waits_out_the_enter_service_delay() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        // Trip on the sag (60 s clears UV1's 10 s window).
        let mut sag = env_with_surfaces(sunny.clone(), 25.0);
        sag.grid.voltage_pu = 0.6;
        let mut ports = PortSlots::default();
        pv.step(&sag, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(ports.electrical.generation_power_w, 0.0);
        assert_eq!(pv.telemetry().get(tk::DER1547_ENTER_SERVICE_S), Some(0.0));

        // Restoration: four 60 s steps stay offline while the delay
        // accumulates, the fifth completes it.
        let mut offline_steps = 0;
        let last_w = loop {
            ports.zero();
            pv.step(&env_nominal, Duration::from_secs(60), &mut ports)
                .unwrap();
            let w = -ports.electrical.generation_power_w;
            if w > 0.0 {
                break w;
            }
            offline_steps += 1;
            assert!(offline_steps < 10, "the reconnection delay never completed");
        };
        assert_eq!(
            offline_steps, 4,
            "300 s at 60 s steps: four offline steps, the fifth reconnected"
        );
        let baseline_w = {
            let mut probe = PV::new(config_single_with_der1547(cat2_settings()));
            probe
                .init(&config_single_with_der1547(cat2_settings()), &env_nominal)
                .unwrap();
            let mut ports = PortSlots::default();
            probe
                .step(&env_nominal, Duration::from_secs(60), &mut ports)
                .unwrap();
            -ports.electrical.generation_power_w
        };
        assert!(
            (last_w - baseline_w).abs() < 1e-6,
            "the reconnected step produces the normal output"
        );
    }

    /// The unconfigured layer's contract: a PV without a `der_1547` block
    /// behaves exactly as the pre-1547 model did (the 0.6 pu sag leaves
    /// full bitwise output - the brownout round's F8 defect, kept as the
    /// explicit unconfigured behavior) and the first excursion is warned
    /// once and counted as one event per disturbance.
    #[test]
    fn witness_der1547_unconfigured_pv_behaves_as_today_and_counts_excursions() {
        let mut pv = PV::new(config_single());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single(), &env_nominal).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        let baseline_w = -ports.electrical.generation_power_w;

        let mut sag = env_with_surfaces(sunny.clone(), 25.0);
        sag.grid.voltage_pu = 0.6;
        ports.zero();
        pv.step(&sag, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            -ports.electrical.generation_power_w, baseline_w,
            "unconfigured: the pre-1547 pinned-source behavior, bitwise"
        );
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
        assert_eq!(
            pv.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
            Some(1.0),
            "the excursion is one counted event"
        );

        // The held sag is still the same disturbance: no second event.
        ports.zero();
        pv.step(&sag, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            pv.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
            Some(1.0)
        );

        // A fresh disturbance after recovery counts again.
        ports.zero();
        pv.step(&env_nominal, Duration::from_secs(900), &mut ports)
            .unwrap();
        ports.zero();
        pv.step(&sag, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            pv.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
            Some(2.0)
        );
    }

    /// A de-energized bus is the extreme under-voltage: a configured
    /// inverter's trip on it is latched, and the return to service follows
    /// the enter-service delay. At the 900 s timestep the delay completes
    /// on the first step with an energized bus, so the existing
    /// outage/island/restoration contract is preserved; at 60 s the delay
    /// holds the inverter off for four steps.
    #[test]
    fn witness_der1547_outage_trip_is_latched_and_reenters_via_the_delay() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        // Utility outage, no backup: the dead bus trips UV2 (0.0 pu is
        // below the 0.45 pu point).
        let mut outage = env_with_surfaces(sunny.clone(), 25.0);
        outage.grid.voltage_pu = 0.0;
        let mut ports = PortSlots::default();
        pv.step(&outage, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.generation_power_w, 0.0);
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert_eq!(
            pv.telemetry().get(tk::DER1547_TRIP_REASON),
            Some(1.0),
            "uv2"
        );

        // Islanded on a backup source at 900 s steps: the enter-service
        // delay (300 s) completes within the first islanded step.
        let mut islanded = env_with_surfaces(sunny.clone(), 25.0);
        islanded.grid.voltage_pu = 0.0;
        islanded.grid.island_bus_voltage_pu = Some(1.0);
        ports.zero();
        pv.step(&islanded, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            -ports.electrical.generation_power_w > 0.0,
            "900 s inside the enter-service windows reconnects the inverter"
        );

        // At 60 s steps the delay holds the inverter off for four steps.
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&outage, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(ports.electrical.generation_power_w, 0.0);
        for step in 1..=4 {
            ports.zero();
            pv.step(&islanded, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(
                ports.electrical.generation_power_w, 0.0,
                "islanded step {step}: the 300 s delay is still running"
            );
            assert_eq!(
                pv.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
                Some(60.0 * step as f64)
            );
        }
        ports.zero();
        pv.step(&islanded, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            -ports.electrical.generation_power_w > 0.0,
            "the fifth islanded step completes the 300 s delay"
        );
    }

    /// The 1547 run state survives a checkpoint round trip: a trip latched
    /// before the save still holds after the restore, and the restored
    /// controller continues the enter-service accumulation exactly as the
    /// original does.
    #[test]
    fn der1547_state_survives_checkpoint_round_trip() {
        let mut pv = PV::new(config_single_with_der1547(cat2_settings()));
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sunny = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 20.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env_nominal = env_with_surfaces(sunny.clone(), 25.0);
        pv.init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();

        // Ride 5 s into the window (no trip yet) at 0.6 pu.
        let mut sag = env_with_surfaces(sunny, 25.0);
        sag.grid.voltage_pu = 0.6;
        let mut ports = PortSlots::default();
        pv.step(&sag, Duration::from_secs(5), &mut ports).unwrap();
        assert_eq!(pv.telemetry().get(tk::DER1547_RIDE_THROUGH_S), Some(5.0));

        let state = pv.save_state().unwrap();
        let mut restored = PV::new(config_single_with_der1547(cat2_settings()));
        restored
            .init(&config_single_with_der1547(cat2_settings()), &env_nominal)
            .unwrap();
        restored.load_state(&state).unwrap();

        // Both continue with the next 5 s step: the original trips (the
        // window completes), and the restored one must trip identically.
        ports.zero();
        pv.step(&sag, Duration::from_secs(5), &mut ports).unwrap();
        ports.zero();
        restored
            .step(&sag, Duration::from_secs(5), &mut ports)
            .unwrap();
        assert_eq!(pv.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert_eq!(
            restored.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the restored controller trips at the same step"
        );
        assert_eq!(
            restored.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            pv.telemetry().get(tk::DER1547_RIDE_THROUGH_S)
        );
    }

    #[test]
    fn temperature_derating_matches_expected_fraction() {
        let cfg = config_single_with_losses(0.0);
        let mut pv = PV::new(cfg.clone());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();

        // Force T_cell = T_ref + 40C at STC irradiance.
        // T_cell = T_amb + G * (NOCT-20)/800 * wind_corr.
        // At wind=1.0 m/s the wind correction is exactly 1.0.
        // with G=1000, NOCT=45 => increment = 31.25C, so T_amb=33.75C gives 65.0C.
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            33.75,
            1.0,
        );
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);
        let expected_fraction = 1.0 + DEFAULT_GAMMA_PER_C * 40.0;
        approx_eq(dc, 5000.0 * expected_fraction);
    }

    #[test]
    fn multi_array_sums_outputs() {
        let cfg = EquipmentConfig::from_typed(
            "PV Multi".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 5000.0,
                arrays: Some(vec![
                    PvArraySpec {
                        capacity_w: 3000.0,
                        tilt_deg: Some(30.0),
                        azimuth_deg: Some(180.0),
                        module_type: None,
                        noct_c: Some(DEFAULT_NOCT_C),
                        array_type: None,
                        sam_lut_path: None,
                        attached_boundary_id: None,
                        shading: None,
                        iam: None,
                        bifacial: None,
                    },
                    PvArraySpec {
                        capacity_w: 2000.0,
                        tilt_deg: Some(20.0),
                        azimuth_deg: Some(90.0),
                        module_type: None,
                        noct_c: Some(DEFAULT_NOCT_C),
                        array_type: None,
                        sam_lut_path: None,
                        attached_boundary_id: None,
                        shading: None,
                        iam: None,
                        bifacial: None,
                    },
                ]),
                ..base_pv_typed_config()
            },
        )
        .unwrap();

        let sid0 = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let sid1 = surface_id_for_orientation(20.0, 90.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![
                SurfaceIrradiance {
                    surface_id: sid0,
                    direct_w_m2: 700.0,
                    diffuse_w_m2: 100.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                },
                SurfaceIrradiance {
                    surface_id: sid1,
                    direct_w_m2: 200.0,
                    diffuse_w_m2: 50.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                },
            ],
            20.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        assert_eq!(pv.arrays.len(), 2);
        assert_eq!(pv.arrays[0].capacity_w, 3000.0);
        assert_eq!(pv.arrays[1].capacity_w, 2000.0);
        assert_eq!(pv.arrays[0].surface_id, Some(sid0));
        assert_eq!(pv.arrays[1].surface_id, Some(sid1));

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert!(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0) > 0.0);
        approx_eq(
            ports.electrical.generation_power_w,
            -pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0),
        );
    }

    #[test]
    fn multi_array_normalizes_azimuth_360_to_0() {
        let cfg = EquipmentConfig::from_typed(
            "PV Multi 360".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 3000.0,
                arrays: Some(vec![PvArraySpec {
                    capacity_w: 3000.0,
                    tilt_deg: Some(30.0),
                    azimuth_deg: Some(360.0),
                    module_type: None,
                    noct_c: Some(DEFAULT_NOCT_C),
                    array_type: None,
                    sam_lut_path: None,
                    attached_boundary_id: None,
                    shading: None,
                    iam: None,
                    bifacial: None,
                }]),
                ..base_pv_typed_config()
            },
        )
        .unwrap();
        let sid = surface_id_for_orientation(30.0, 0.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 700.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            20.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        assert_eq!(pv.arrays.len(), 1);
        assert_eq!(pv.arrays[0].azimuth_deg, 0.0);
        assert_eq!(pv.arrays[0].surface_id, Some(sid));
    }

    #[test]
    fn power_limit_curtails_and_reports_telemetry() {
        let mut pv = PV::new(config_single());
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            20.0,
        );
        pv.init(&config_single(), &env).unwrap();

        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 1500.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0), 1500.0);
        assert!(pv.telemetry().get(tk::CURTAILMENT_KW).unwrap_or(0.0) > 0.0);
        approx_eq(ports.electrical.generation_power_w, -1500.0);
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// ELECTRIC/REACTIVE capabilities. PV generation depends on live
    /// irradiance the checkpoint does not carry, so the restore publishes
    /// the zero-flow truth — the same face the fix implements.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let mut pv = PV::new(config_single());
        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 2.3,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        let state = pv.save_state().unwrap();

        let mut restored = PV::new(config_single());
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a PV checkpoint must restore a contract-valid output");
    }

    #[test]
    fn save_and_load_state_round_trip_power_limit() {
        let mut pv = PV::new(config_single());
        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 2.3,
            ramp_rate_w_per_s: None,
        })
        .unwrap();

        let state = pv.save_state().unwrap();
        let mut restored = PV::new(config_single());
        restored.load_state(&state).unwrap();
        let state2 = restored.save_state().unwrap();
        assert_eq!(state, state2);
    }

    /// T-0424 regression: `q_setpoint_source` must survive a checkpoint
    /// round-trip so `q_source` telemetry reflects the *checkpointed* source
    /// after a restore, not a stale live value. `load_state` runs on
    /// already-stepped equipment (Dwelling::load_checkpoint), so a checkpoint
    /// whose active source is PowerSetpoint (3) restored onto a PV whose live
    /// source is ReactiveSetpoint (1) must report `power_setpoint` after step,
    /// not the stale `reactive_setpoint`. Before persisting `q_setpoint_source`
    /// the restore skipped the source reset whenever `q_setpoint_active` was
    /// true, leaving the wrong live value in place.
    #[test]
    fn q_setpoint_source_survives_checkpoint_round_trip() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV QRT".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        // Source PV: the checkpointed state was captured with a commanded
        // zero from PowerSetpoint (source = 3 = power_setpoint).
        let mut source = PV::new(cfg.clone());
        source.init(&cfg, &env).unwrap();
        source
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: Some(0.0),
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let state = source.save_state().unwrap();

        // Destination PV: already live with a *different* active source
        // (ReactiveSetpoint, source = 1) before the checkpoint is loaded.
        let mut restored = PV::new(cfg.clone());
        restored.init(&cfg, &env).unwrap();
        restored
            .apply_control(&ControlSignal::ReactiveSetpoint { var: 5000.0 })
            .unwrap();
        restored.load_state(&state).unwrap();

        let mut ports = PortSlots::default();
        restored
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();

        // q_source must report power_setpoint (3.0), the checkpointed source,
        // not the stale ReactiveSetpoint (1.0).
        let q_source = restored.telemetry().get(tk::Q_SOURCE).unwrap();
        approx_eq(q_source, 3.0);
        // The commanded zero must also hold through the restore.
        let q = restored.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 0.0);
    }

    /// Regression: `load_state` must re-derive the cached `zip_pf` from the
    /// restored `power_factor`, otherwise a PowerFactorSetpoint applied
    /// before the checkpoint is silently dropped from the baseline Q path.
    #[test]
    fn load_state_rederives_zip_pf_from_restored_power_factor() {
        let mut pv = PV::new(config_single());
        pv.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.9 })
            .unwrap();
        let state = pv.save_state().unwrap();

        let mut restored = PV::new(config_single());
        restored.load_state(&state).unwrap();

        assert_eq!(restored.power_factor, 0.9);
        assert_eq!(
            restored.zip_pf,
            hares_physics::zip::ZipLoad::reactive_only(0.0, 0.0, 1.0, 0.9)
        );
        // The inspection surface agrees with the live Q path.
        assert_eq!(
            restored.resolved_zip(),
            Some(ResolvedZip::reactive_only(restored.zip_pf))
        );
    }

    #[test]
    fn hpxml_keys_and_module_type_parse_into_array() {
        let cfg = EquipmentConfig::from_typed(
            "PV HPXML".to_string(),
            "PV".to_string(),
            PvConfig {
                equipment_id: None,
                zone_id: None,
                capacity_w: 4200.0,
                tilt_deg: Some(27.0),
                azimuth_deg: Some(200.0),
                attached_boundary_id: None,
                module_type: Some("thin_film".to_string()),
                noct_c: Some(DEFAULT_NOCT_C),
                array_type: None,
                system_losses_fraction: Some(DEFAULT_SYSTEM_LOSSES_FRACTION),
                inverter_efficiency: Some(0.96),
                inverter_capacity_w: None,
                power_factor: Some(DEFAULT_POWER_FACTOR),
                surface_resolution_deg: Some(5.0),
                sam_lut_path: None,
                soiling: None,
                shading: None,
                arrays: None,
                der_1547: None,
                export_limit_w: None,
                iam: None,
                inverter_model: None,
                bifacial: None,
            },
        )
        .unwrap();
        let sid = surface_id_for_orientation(27.0, 200.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            20.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        assert_eq!(pv.arrays.len(), 1);
        assert_eq!(pv.arrays[0].module_type, ModuleType::ThinFilm);
        assert_eq!(pv.arrays[0].capacity_w, 4200.0);
    }

    #[test]
    fn surface_id_quantization_is_deterministic() {
        let a = surface_id_for_orientation(32.4, 183.0, 5.0).unwrap();
        let b = surface_id_for_orientation(32.3, -177.0, 5.0).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn registry_registers_pv() {
        let registry = crate::EquipmentRegistry::new();
        assert!(registry.get("PV").is_some());
    }

    #[test]
    fn temperature_model_uses_noct_factor_definition() {
        let noct_factor = (DEFAULT_NOCT_C - NOCT_REFERENCE_TEMP_C) / NOCT_REFERENCE_IRRADIANCE_W_M2;
        approx_eq(noct_factor, 0.03125);
    }

    #[test]
    fn wind_correction_is_unity_at_noct_reference_speed() {
        // At NOCT reference wind speed (1 m/s), the wind correction factor
        // must be exactly 1.0, making the result identical to the basic NOCT model.
        let noct = DEFAULT_NOCT_C;
        let t_amb = 20.0;
        let irr = 800.0;
        let basic = t_amb + irr * (noct - NOCT_REFERENCE_TEMP_C) / NOCT_REFERENCE_IRRADIANCE_W_M2;
        let wind_adjusted = cell_temperature_noct_wind(t_amb, irr, noct, 1.0);
        approx_eq(basic, wind_adjusted);
    }

    #[test]
    fn higher_wind_speed_reduces_cell_temperature() {
        let noct = DEFAULT_NOCT_C;
        let t_amb = 25.0;
        let irr = 1000.0;
        let t_calm = cell_temperature_noct_wind(t_amb, irr, noct, 0.5);
        let t_moderate = cell_temperature_noct_wind(t_amb, irr, noct, 5.0);
        let t_windy = cell_temperature_noct_wind(t_amb, irr, noct, 10.0);
        // Cell temp must decrease monotonically with increasing wind speed.
        assert!(t_calm > t_moderate, "calm {t_calm} > moderate {t_moderate}");
        assert!(
            t_moderate > t_windy,
            "moderate {t_moderate} > windy {t_windy}"
        );
        // At 10 m/s the wind correction is 9.5/(5.7+38) = ~0.217, so cell temp
        // rise above ambient should be ~22% of the no-wind rise.
        let rise_calm = t_calm - t_amb;
        let rise_windy = t_windy - t_amb;
        assert!(
            rise_windy < rise_calm * 0.30,
            "windy rise {rise_windy} should be << calm rise {rise_calm}"
        );
    }

    #[test]
    fn wind_cooling_increases_pv_output() {
        // Higher wind → lower cell temp → less temperature derating → more power.
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(1);
        let cfg =
            EquipmentConfig::from_typed("PV Wind".to_string(), "PV".to_string(), cfg).unwrap();

        // Calm day (0.5 m/s)
        let env_calm = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 900.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            0.5,
        );
        let mut pv_calm = PV::new(cfg.clone());
        pv_calm.init(&cfg, &env_calm).unwrap();
        let mut ports_calm = PortSlots::default();
        pv_calm
            .step(&env_calm, Duration::from_secs(60), &mut ports_calm)
            .unwrap();
        let power_calm = -ports_calm.electrical.generation_power_w;

        // Windy day (8 m/s)
        let env_windy = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 900.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            8.0,
        );
        let mut pv_windy = PV::new(cfg.clone());
        pv_windy.init(&cfg, &env_windy).unwrap();
        let mut ports_windy = PortSlots::default();
        pv_windy
            .step(&env_windy, Duration::from_secs(60), &mut ports_windy)
            .unwrap();
        let power_windy = -ports_windy.electrical.generation_power_w;

        assert!(
            power_windy > power_calm,
            "windy power {power_windy} should exceed calm power {power_calm}"
        );
    }

    // --- Regression tests for code-review fixes ---

    /// When DC output exceeds the inverter AC rating, output must be clamped to
    /// the inverter capacity and the difference tracked as `inverter_clipping_w`.
    #[test]
    fn inverter_clipping_limits_ac_output() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        // 5 kW DC array at STC, 96% efficient inverter would give ~4.8 kW AC.
        // Set inverter_capacity_w = 3.0 to force clipping.
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(1);
        cfg.inverter_capacity_w = Some(3000.0);
        let cfg =
            EquipmentConfig::from_typed("PV Clip".to_string(), "PV".to_string(), cfg).unwrap();

        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        let clipping_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap_or(0.0);

        // AC output must be clamped at inverter rating.
        approx_eq(ac_w, 3000.0);
        // Clipping must be positive (actual DC-derived AC minus the cap).
        assert!(
            clipping_w > 0.0,
            "expected inverter_clipping_w > 0, got {clipping_w}"
        );
        // Port contribution must reflect clamped value.
        approx_eq(ports.electrical.generation_power_w, -3000.0);
    }

    /// With power_factor=0.9, a *generating* PV supplies vars, so the signed
    /// bus Q must equal `-|P| · tan(acos(0.9))` (negative) on every channel:
    /// port == CoreOutput == telemetry.
    #[test]
    fn power_factor_produces_reactive_power() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(2);
        cfg.inverter_efficiency = Some(1.0);
        cfg.power_factor = Some(0.9);
        let cfg = EquipmentConfig::from_typed("PV Q".to_string(), "PV".to_string(), cfg).unwrap();

        // At 25°C cell temp, 1000 W/m² → DC = 5 kW, AC = 5 kW (eff=1.0, T_derate at T_ref).
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        let q_var = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0);
        let co_q = pv
            .core_output()
            .flows
            .reactive_power_var
            .expect("PV REACTIVE cap => CoreOutput Q must be Some");

        // Generating PV at pf<1 supplies vars → bus Q is negative.
        assert!(
            q_var < 0.0,
            "expected negative reactive_power_var (supplying), got {q_var}"
        );
        let expected_q = -ac_w * (0.9_f64.acos().tan());
        assert!(
            (q_var - expected_q).abs() < 1e-6,
            "expected q={expected_q}, got {q_var}"
        );
        // Unified convention: telemetry, CoreOutput, and port reactive delta
        // must all carry the same signed value.
        approx_eq(q_var, co_q);
        approx_eq(ports.electrical.reactive_power_var, q_var);
        // Active power: port generation is negative; CoreOutput is Generation(+|P|).
        approx_eq(ports.electrical.generation_power_w, -ac_w);
        assert!(matches!(
            pv.core_output().flows.electric_w,
            Some(ElectricPower::Generation(_))
        ));
    }

    /// A commanded ReactiveSetpoint of exactly 0.0 is an absolute override:
    /// it must force Q = 0 even though the pf = 0.9 baseline would otherwise
    /// supply vars while generating (`Some(0.0)` is distinct from `None`).
    #[test]
    fn reactive_setpoint_zero_forces_q_zero_over_pf_baseline() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(2);
        cfg.inverter_efficiency = Some(1.0);
        cfg.power_factor = Some(0.9);
        let cfg = EquipmentConfig::from_typed("PV Q0".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        // Baseline: generating at pf = 0.9 supplies vars (Q < 0).
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let baseline_q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(
            baseline_q < 0.0,
            "pf=0.9 generating baseline must supply vars (Q<0), got {baseline_q}"
        );

        // Commanded zero must beat the baseline on all three channels.
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 0.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        approx_eq(pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap(), 0.0);
        approx_eq(pv.core_output().flows.reactive_power_var.unwrap(), 0.0);
        approx_eq(ports.electrical.reactive_power_var, 0.0);
    }

    /// T-0424: A PV with power_factor=0.95 must produce Q=0.0 when
    /// ReactiveSetpoint { var: 0.0 } is explicitly commanded. The explicit
    /// zero must not be overridden by the PF baseline fallback.
    #[test]
    fn reactive_zero_setpoint_not_overridden_by_pf() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV QZ".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 0.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 0.0);
    }

    /// T-0424: A PV with power_factor=0.95 and no explicit Q setpoint must
    /// derive Q from PF (non-zero). Default q_setpoint_var=None falls
    /// through to the PF baseline path.
    #[test]
    fn pf_fallback_when_no_q_setpoint() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV PF".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        // Must produce PF-derived Q with no explicit setpoint — non-zero.
        assert!(
            q.abs() > 1e-9,
            "expected PF-derived Q (non-zero) but got {q}"
        );
    }

    /// T-0424: Applying PowerFactorSetpoint after ReactiveSetpoint must clear
    /// the explicit Q override and re-engage the PF baseline.
    #[test]
    fn power_factor_setpoint_clears_q_active_flag() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV PFC".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        // Set an explicit Q override via ReactiveSetpoint.
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 5000.0 })
            .unwrap();
        // Then send PowerFactorSetpoint to clear it and re-engage PF baseline.
        pv.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.95 })
            .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        // PF=0.95 with positive P power must produce non-zero Q.
        assert!(
            q.abs() > 1e-9,
            "expected PF-derived Q (non-zero) after PowerFactorSetpoint cleared \
             ReactiveSetpoint, got {q}"
        );
    }

    /// T-0424: PowerSetpoint with reactive_power_var=Some(0.0) must force Q=0
    /// even when the PF baseline would otherwise produce non-zero Q.
    #[test]
    fn power_setpoint_with_q_zero() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV PS".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        // PowerSetpoint with active_power_w=3.0 and reactive_power_var=Some(0.0)
        // should force Q to zero.
        pv.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: Some(0.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 0.0);
    }

    /// A misconfigured power_factor outside (0, 1] must fail at init (via
    /// PvConfig::validate) instead of being silently clamped — matching
    /// battery/EV config validation.
    #[test]
    fn out_of_range_power_factor_rejected_at_init() {
        // NaN is excluded: serde_json cannot represent NaN, so it never
        // survives the typed-config round-trip (it becomes null → None).
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        for bad_pf in [-0.5, 0.0, 1.2] {
            let mut cfg = base_pv_typed_config();
            cfg.power_factor = Some(bad_pf);
            let cfg =
                EquipmentConfig::from_typed("PV badpf".to_string(), "PV".to_string(), cfg).unwrap();
            let env = env_with_surfaces(
                vec![SurfaceIrradiance {
                    surface_id: sid,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                25.0,
            );
            let mut pv = PV::new(cfg.clone());
            let err = pv
                .init(&cfg, &env)
                .expect_err("power_factor outside (0, 1] must be rejected at init");
            assert!(
                err.to_string().contains("power_factor"),
                "unexpected error for pf={bad_pf}: {err}"
            );
        }
    }

    /// ThinFilm has a smaller gamma than Standard so it loses less power at elevated
    /// temperatures: at the same high cell temperature, ThinFilm must output more DC.
    #[test]
    fn module_type_gamma_affects_temperature_derating() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();

        let make_cfg = |module_type: &str| {
            let mut cfg = base_pv_typed_config();
            cfg.equipment_id = Some(3);
            cfg.inverter_efficiency = Some(1.0);
            cfg.system_losses_fraction = Some(0.0);
            cfg.module_type = Some(module_type.to_string());
            EquipmentConfig::from_typed(format!("PV {module_type}"), "PV".to_string(), cfg).unwrap()
        };

        // T_amb = 33.75°C → T_cell = 33.75 + 1000*(45-20)/800 = 65°C (40°C above T_ref).
        // Use wind=1.0 so the wind correction factor is exactly 1.0.
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            33.75,
            1.0,
        );

        let mut pv_std = PV::new(make_cfg("standard"));
        let cfg_std = make_cfg("standard");
        pv_std.init(&cfg_std, &env).unwrap();
        let mut ports = PortSlots::default();
        pv_std
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        let dc_standard = pv_std.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);

        let mut pv_tf = PV::new(make_cfg("thin film"));
        let cfg_tf = make_cfg("thin film");
        pv_tf.init(&cfg_tf, &env).unwrap();
        let mut ports2 = PortSlots::default();
        pv_tf
            .step(&env, Duration::from_secs(60), &mut ports2)
            .unwrap();
        let dc_thinfilm = pv_tf.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);

        // ThinFilm gamma is less negative → less derating → higher output at elevated temp.
        assert!(
            dc_thinfilm > dc_standard,
            "ThinFilm ({dc_thinfilm:.4} kW) should exceed Standard ({dc_standard:.4} kW) at elevated temperature"
        );

        // Verify exact values against PVWatts v8 gammas.
        // Standard: gamma = -0.0047, ThinFilm: gamma = -0.0020, delta_T = 40°C.
        approx_eq(dc_standard, 5000.0 * (1.0 + (-0.0047_f64) * 40.0));
        approx_eq(dc_thinfilm, 5000.0 * (1.0 + (-0.0020_f64) * 40.0));
    }

    /// Raw configs are not supported for PV; typed config is required.
    #[test]
    fn raw_config_rejected_in_init() {
        let mut raw = HashMap::new();
        raw.insert("equipment_id".to_string(), 4.0.into());
        raw.insert("capacity_w".to_string(), (-1000.0_f64).into());
        raw.insert("tilt_deg".to_string(), 30.0.into());
        raw.insert("azimuth_deg".to_string(), 180.0.into());
        raw.insert("surface_resolution_deg".to_string(), 5.0.into());
        let cfg = EquipmentConfig::raw("PV Bad".to_string(), "PV".to_string(), raw);

        // new() must not panic; the error is deferred.
        let mut pv = PV::new(cfg.clone());

        let env = env_with_surfaces(vec![], 25.0);
        let err = pv.init(&cfg, &env).unwrap_err();
        assert!(
            err.to_string().contains("typed config"),
            "expected typed-only error, got: {err}"
        );
    }

    #[test]
    fn typed_sam_lut_csv_drives_ac_output() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        // LUT entry: zenith=30°, azimuth=180° → solar_altitude=60°, azimuth=180°.
        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        env.weather.solar_altitude_deg = 60.0;
        env.weather.solar_azimuth_deg = 180.0;
        let (_dir, path) = temp_lut_path("pv_lut", "csv");
        write_pv_lut_csv(&path, 2.75);

        let mut typed = base_pv_typed_config();
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv csv lut");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv csv lut");
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0), 2750.0);
    }

    #[test]
    fn typed_sam_lut_parquet_drives_ac_output() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        // LUT entry: zenith=30°, azimuth=180° → solar_altitude=60°, azimuth=180°.
        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        env.weather.solar_altitude_deg = 60.0;
        env.weather.solar_azimuth_deg = 180.0;
        let (_dir, path) = temp_lut_path("pv_lut", "parquet");
        write_pv_lut_parquet(&path, 3.10); // the column is the adapter's kW

        let mut typed = base_pv_typed_config();
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv parquet lut");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv parquet lut");
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0), 3100.0);
    }

    // --- System losses fraction tests ---

    #[test]
    fn system_losses_fraction_reduces_dc_power() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let surfaces = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 1_000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];

        // Zero losses config.
        let cfg_zero = config_single_with_losses(0.0);
        let env = env_with_surfaces_full(surfaces.clone(), 25.0, 1.0);
        let mut pv_zero = PV::new(cfg_zero.clone());
        pv_zero.init(&cfg_zero, &env).unwrap();
        let mut ports = PortSlots::default();
        pv_zero
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        let dc_zero = pv_zero.telemetry().get(tk::DC_POWER_KW).unwrap();

        // Default 14% losses config.
        let cfg_default = config_single();
        let mut pv_default = PV::new(cfg_default.clone());
        pv_default.init(&cfg_default, &env).unwrap();
        let mut ports2 = PortSlots::default();
        pv_default
            .step(&env, Duration::from_secs(60), &mut ports2)
            .unwrap();
        let dc_default = pv_default.telemetry().get(tk::DC_POWER_KW).unwrap();

        approx_eq(dc_default, dc_zero * (1.0 - DEFAULT_SYSTEM_LOSSES_FRACTION));
    }

    #[test]
    fn system_losses_fraction_typed_config_is_accepted() {
        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(41);
        typed.system_losses_fraction = Some(0.10);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        approx_eq(pv.system_losses_fraction, 0.10);
    }

    #[test]
    fn system_losses_out_of_range_rejected() {
        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(42);
        typed.system_losses_fraction = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        let err = pv.init(&cfg, &env).unwrap_err();
        assert!(
            err.to_string().contains("system_losses_fraction"),
            "expected typed validation error, got: {err}"
        );
    }

    // --- LUT nearest-neighbor normalization test ---

    #[test]
    fn lut_nearest_neighbor_uses_normalized_distance() {
        // Force NN fallback by placing entries at non-adjacent corners of a 3-point
        // zenith axis, so the query zenith=45 bracket (indices 0,1) finds no data.
        // Point A: zenith=10, GHI=1200, output=1.0
        // Point B: zenith=80, GHI=0, output=5.0
        // The trilinear bracket for zenith=45 spans indices 0..1, but neither
        // (0,*,0,*,*,*) nor (1,*,0,*,*,*) exist for the GHI=100 bracket.
        // With normalization, zenith range=70, GHI range=1200.
        // Point A (zenith=10,GHI=1200): norm_dist = ((45-10)/70)^2 + ((100-1200)/1200)^2 = 0.25+0.84 = 1.09
        // Point B (zenith=80,GHI=0): norm_dist = ((45-80)/70)^2 + ((100-0)/1200)^2 = 0.25+0.007 = 0.257
        // So NN picks B (value=5.0).
        let lut = PvLut::from_raw(
            vec![10.0, 40.0, 80.0], // 3 zenith values → query=45 brackets [1,2] (40,80) — no, query=45
            vec![180.0],            // azimuth values unchanged
            vec![0.0, 600.0, 1200.0], // 3 GHI values → query=100 brackets [0,1] (0,600)
            vec![500.0],
            vec![100.0],
            vec![25.0],
            vec![
                ([0, 0, 2, 0, 0, 0], 1.0), // zenith=10, azimuth=180, GHI=1200
                ([2, 0, 0, 0, 0, 0], 5.0), // zenith=80, azimuth=180, GHI=0
            ],
        );
        let (result, _) = lut.interpolate(45.0, 180.0, 100.0, 500.0, 100.0, 25.0);
        // query=(45,100) vs A=(10,1200) vs B=(80,0)
        // Norm zenith: (45-10)/(80-10)=0.5 for query, (10-10)/70=0 for A, (80-10)/70=1 for B
        // Norm GHI: (100-0)/1200=0.083 for query, (1200-0)/1200=1 for A, (0-0)/1200=0 for B
        // dist_A = (0.5-0)^2 + (0.083-1)^2 = 0.25 + 0.841 = 1.091
        // dist_B = (0.5-1)^2 + (0.083-0)^2 = 0.25 + 0.007 = 0.257
        // B wins (value=5.0)
        approx_eq(result, 5.0);
    }

    #[test]
    fn lut_sparse_grid_falls_back_to_nearest_neighbor() {
        // Sparse LUT: only 2 entries in a 6-point axis bracket — far fewer
        // than the 2^6 = 64 corners needed for multi-linear.  Querying
        // between the gap forces nearest-neighbor fallback.
        let lut = PvLut::from_raw(
            vec![20.0, 40.0, 60.0],
            vec![160.0, 180.0, 200.0],
            vec![200.0, 500.0, 800.0],
            vec![150.0, 450.0, 750.0],
            vec![50.0, 150.0, 250.0],
            vec![15.0, 25.0, 35.0],
            // Only 2 corners populated (~7% of 64) — multi-linear must fail.
            vec![
                ([0, 0, 0, 0, 0, 0], 1.5), // (20,160,200,150,50,15)
                ([2, 2, 2, 2, 2, 2], 4.0), // (60,200,800,750,250,35)
            ],
        );
        let (_val, method) = lut.interpolate(40.0, 180.0, 500.0, 450.0, 150.0, 25.0);
        assert_eq!(
            method,
            InterpolationMethod::NearestNeighbor,
            "sparse LUT with <64 corners must fall back to nearest-neighbor"
        );
    }

    #[test]
    fn lut_dense_grid_uses_multilinear_interpolation() {
        // Dense LUT: all 64 corners of every 2-element bracket are
        // populated.  Multi-linear interpolation must succeed.
        let zens = vec![20.0, 70.0];
        let azims = vec![180.0];
        let ghis = vec![200.0, 800.0];
        let dnis = vec![150.0, 600.0];
        let dhis = vec![50.0, 200.0];
        let temps = vec![25.0];
        // Populate all 2^6 = 64 entries.
        let mut entries = Vec::with_capacity(64);
        for zi in [0usize, 1] {
            for ai in [0usize] {
                for gi in [0usize, 1] {
                    for di in [0usize, 1] {
                        for dhi in [0usize, 1] {
                            {
                                let ti = 0usize;
                                let val =
                                    (zi as f64) * 10.0 + (gi as f64) * 2.0 + (di as f64) * 0.5;
                                entries.push(([zi, ai, gi, di, dhi, ti], val));
                            }
                        }
                    }
                }
            }
        }
        let lut = PvLut::from_raw(zens, azims, ghis, dnis, dhis, temps, entries);
        let (_val, method) = lut.interpolate(45.0, 180.0, 500.0, 375.0, 125.0, 25.0);
        assert_eq!(
            method,
            InterpolationMethod::Multilinear,
            "dense LUT with all 64 corners must use multi-linear interpolation"
        );
    }

    #[test]
    fn lut_interpolation_method_telemetry_updated_on_fallback() {
        // Verify that after a step with a sparse LUT (NN fallback),
        // the telemetry method is set to 1.0 and the fallback count
        // increments.

        let (_dir, path) = temp_lut_path("pv_lut_nn_telemetry", "parquet");
        // Write a sparse Parquet LUT with only 2 entries in a 6-element grid.
        let schema = Arc::new(Schema::new(vec![
            Field::new("solar_zenith_deg", DataType::Float64, false),
            Field::new("solar_azimuth_deg", DataType::Float64, false),
            Field::new("ghi", DataType::Float64, false),
            Field::new("dni", DataType::Float64, false),
            Field::new("dhi", DataType::Float64, false),
            Field::new("temp_c", DataType::Float64, false),
            Field::new("ac_power_kw", DataType::Float64, false),
        ]));
        let zeniths = Float64Array::from(vec![20.0, 60.0]);
        let azimuths = Float64Array::from(vec![180.0, 180.0]);
        let ghis = Float64Array::from(vec![200.0, 800.0]);
        let dnis = Float64Array::from(vec![150.0, 600.0]);
        let dhis = Float64Array::from(vec![50.0, 200.0]);
        let temps = Float64Array::from(vec![25.0, 25.0]);
        let acs = Float64Array::from(vec![1.5, 4.0]);
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(zeniths),
                Arc::new(azimuths),
                Arc::new(ghis),
                Arc::new(dnis),
                Arc::new(dhis),
                Arc::new(temps),
                Arc::new(acs),
            ],
        )
        .unwrap();
        let file = std::fs::File::create(&path).unwrap();
        let kv = vec![
            KeyValue {
                key: "harvest_lut_latitude_deg".into(),
                value: Some("40.0".into()),
            },
            KeyValue {
                key: "harvest_lut_longitude_deg".into(),
                value: Some("-105.0".into()),
            },
        ];
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(kv))
            .build();
        let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(30);
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(1.0);
        typed.system_losses_fraction = Some(0.0);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 800.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv with sparse lut");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv with sparse lut");
        assert!(
            pv.telemetry().get(tk::PV_LUT_INTERP_METHOD).unwrap_or(0.0) >= 0.5,
            "sparse LUT must set interp method to nearest-neighbor (1.0)"
        );
        assert!(
            pv.telemetry()
                .get(tk::PV_LUT_NN_FALLBACK_COUNT)
                .unwrap_or(0.0)
                > 0.0,
            "sparse LUT must increment NN fallback count"
        );
    }

    // --- DC/AC ratio init warnings ---

    /// Builds and initializes a single- (or multi-) array PV with the given
    /// DC capacity and inverter sizing, returning the drained init-warning
    /// messages.
    fn pv_init_warnings(
        dc_w: f64,
        inverter_capacity_w: Option<f64>,
        arrays: Option<Vec<PvArraySpec>>,
    ) -> Vec<String> {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut typed = base_pv_typed_config();
        typed.capacity_w = dc_w;
        typed.inverter_capacity_w = inverter_capacity_w;
        typed.arrays = arrays;
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            20.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        let mut drained = Vec::new();
        pv.drain_warnings(&mut drained);
        drained.into_iter().map(|w| w.message).collect()
    }

    fn microinverter_array(capacity_w: f64) -> PvArraySpec {
        PvArraySpec {
            capacity_w,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: Some(DEFAULT_NOCT_C),
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading: None,
            iam: None,
            bifacial: None,
        }
    }

    #[test]
    fn init_warns_once_for_ratios_below_the_typical_dc_ac_band() {
        for (dc_w, ac_w, ratio) in [
            (250.0, 1000.0, "0.25"),
            (400.0, 800.0, "0.50"),
            (400.0, 600.0, "0.67"),
            (600.0, 800.0, "0.75"),
        ] {
            let warnings = pv_init_warnings(dc_w, Some(ac_w), None);
            assert_eq!(
                warnings.len(),
                1,
                "{dc_w} W DC / {ac_w} W AC must warn exactly once: {warnings:?}"
            );
            assert!(
                warnings[0].contains(ratio),
                "the warning must name the ratio: {}",
                warnings[0]
            );
            assert!(
                warnings[0].contains("oversized"),
                "a ratio below the band must name the oversized-inverter concern: {}",
                warnings[0]
            );
        }
    }

    #[test]
    fn init_warns_once_at_the_din_vde_plugin_ceiling_ratio() {
        // DIN VDE V 0126-95:2025-12 plug-in solar: 2,000 Wp / 800 VA.
        let warnings = pv_init_warnings(2000.0, Some(800.0), None);
        assert_eq!(
            warnings.len(),
            1,
            "the 2.50 ceiling must warn exactly once: {warnings:?}"
        );
        assert!(warnings[0].contains("2.50"), "warning: {}", warnings[0]);
        assert!(
            warnings[0].contains("clipping"),
            "a ratio above the band must name the clipping concern: {}",
            warnings[0]
        );
    }

    #[test]
    fn init_warns_once_for_multi_array_total_dc_outside_the_typical_band() {
        // Total DC = 600 W over two arrays against an 800 W inverter: 0.75.
        let warnings = pv_init_warnings(
            600.0,
            Some(800.0),
            Some(vec![microinverter_array(400.0), microinverter_array(200.0)]),
        );
        assert_eq!(
            warnings.len(),
            1,
            "the multi-array total ratio must warn exactly once: {warnings:?}"
        );
        assert!(warnings[0].contains("0.75"), "warning: {}", warnings[0]);
    }

    #[test]
    fn init_emits_no_dc_ac_warning_within_the_typical_band() {
        for (dc_w, ac_w) in [
            (4000.0, 5000.0),
            (5000.0, 5000.0),
            (7500.0, 5000.0),
            (10000.0, 5000.0),
        ] {
            let warnings = pv_init_warnings(dc_w, Some(ac_w), None);
            assert!(
                warnings.is_empty(),
                "ratio {} sits in the typical band and must not warn: {warnings:?}",
                dc_w / ac_w
            );
        }
        // The summed arrays are exactly at the lower typical-band edge.
        // The tolerated top-level mismatch sits just below it, so using that
        // field instead of the array sum would emit a spurious warning.
        let warnings = pv_init_warnings(
            599.9995,
            Some(750.0),
            Some(vec![microinverter_array(400.0), microinverter_array(200.0)]),
        );
        assert!(
            warnings.is_empty(),
            "the multi-array 600 W / 750 W ratio must not warn: {warnings:?}"
        );

        // Omitted inverter_capacity_w defaults to the DC capacity (ratio 1.0).
        let warnings = pv_init_warnings(5000.0, None, None);
        assert!(
            warnings.is_empty(),
            "the 1:1 inverter default must not warn: {warnings:?}"
        );
    }

    #[test]
    fn window_edge_ratios_step_within_the_inverter_ceiling() {
        // The window's edges are newly buildable, so their runtime half needs
        // covering too: the 5 kW base array at full sun gives DC ~4.27 kW, so
        // a 2 kW inverter is ratio 2.50 (clipping binds) and a 20 kW inverter
        // is ratio 0.25 (nothing clips). Equipment telemetry is SI watts;
        // `report.rs` converts to the channel's declared unit at write time.
        for inv_cap_w in [2000.0, 20_000.0] {
            let (mut pv, env) = make_inverter_pv(inv_cap_w);
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
            let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            let clipped_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
            assert!(
                ac_w.is_finite() && ac_w >= 0.0 && ac_w <= inv_cap_w + 1e-6,
                "a {inv_cap_w} W inverter must cap AC at its ceiling, got {ac_w} W"
            );
            assert!(
                dc_w.is_finite() && clipped_w.is_finite() && clipped_w >= 0.0,
                "a {inv_cap_w} W inverter: dc {dc_w} W, clipping {clipped_w} W"
            );
            // The clipped case accounts for the whole difference; the
            // oversized case clips nothing and passes DC through.
            let expected_ac = dc_w.min(inv_cap_w);
            assert!(
                (ac_w - expected_ac).abs() < 1e-6
                    && (clipped_w - (dc_w - expected_ac)).abs() < 1e-6,
                "a {inv_cap_w} W inverter: dc {dc_w} W, ac {ac_w} W, clipping {clipped_w} W"
            );
        }
    }

    // --- Inverter model tests ---

    fn make_inverter_pv(inv_cap_w: f64) -> (PV, EnvironmentState) {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(30);
        typed.inverter_efficiency = Some(1.0);
        typed.system_losses_fraction = Some(0.0);
        typed.inverter_capacity_w = Some(inv_cap_w);
        typed.power_factor = Some(1.0);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        (pv, env)
    }

    #[test]
    fn inverter_watt_priority_preserves_p_reduces_q() {
        let (mut pv, env) = make_inverter_pv(4000.0);
        pv.inverter_priority = InverterPriority::Watt;
        pv.q_setpoint_var = Some(3000.0);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let s = (p * p + q * q).sqrt();
        let p_raw = {
            let (mut pv_unlimited, env_unlimited) = make_inverter_pv(6000.0);
            pv_unlimited.inverter_priority = InverterPriority::Watt;
            pv_unlimited.q_setpoint_var = Some(3000.0);
            let mut ports_unlimited = PortSlots::default();
            pv_unlimited
                .step(
                    &env_unlimited,
                    Duration::from_secs(60),
                    &mut ports_unlimited,
                )
                .unwrap();
            pv_unlimited.telemetry().get(tk::AC_POWER_KW).unwrap()
        };
        let p_expected = p_raw.min(4000.0);
        let q_max = (4.0_f64.powi(2) - p_expected.powi(2)).max(0.0).sqrt();
        let q_expected = super::enforce_min_pf(
            p_expected,
            3000.0_f64.clamp(-q_max, q_max),
            pv.inverter_min_pf.unwrap(),
        );
        approx_eq(p, p_expected);
        approx_eq(q, q_expected);
        assert!(p <= 4000.0 + 1e-6);
        assert!(s <= 4000.0 + 1e-6, "S={s} exceeds the inverter cap 4000 W");
        assert!(
            q < 3000.0,
            "Q={q} should be reduced from the requested 3000 var"
        );
    }

    #[test]
    fn inverter_var_priority_preserves_q_reduces_p() {
        let (mut pv, env) = make_inverter_pv(4000.0);
        pv.inverter_priority = InverterPriority::Var;
        pv.q_setpoint_var = Some(2000.0);
        pv.inverter_min_pf = None;
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let s = (p * p + q * q).sqrt();
        approx_eq(q, 2000.0);
        let max_p = (4000.0_f64.powi(2) - 2000.0_f64.powi(2)).sqrt();
        assert!((p - max_p).abs() < 1e-6, "P={p}, expected {max_p}");
        assert!(s <= 4000.0 + 1e-6);
    }

    #[test]
    fn inverter_cpf_priority_scales_proportionally() {
        let (mut pv, env) = make_inverter_pv(3000.0);
        pv.inverter_priority = InverterPriority::Cpf;
        pv.q_setpoint_var = Some(2000.0);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let s = (p * p + q * q).sqrt();
        assert!(s <= 3000.0 + 1e-6, "S={s} exceeds the inverter cap 3000 W");
        let (mut pv_unlimited, env_unlimited) = make_inverter_pv(6000.0);
        pv_unlimited.inverter_priority = InverterPriority::Cpf;
        pv_unlimited.q_setpoint_var = Some(2000.0);
        let mut ports_unlimited = PortSlots::default();
        pv_unlimited
            .step(
                &env_unlimited,
                Duration::from_secs(60),
                &mut ports_unlimited,
            )
            .unwrap();
        let p_raw = pv_unlimited.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q_raw = pv_unlimited
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .unwrap();
        let s_raw = (p_raw * p_raw + q_raw * q_raw).sqrt();
        let scale = 3000.0 / s_raw;
        approx_eq(p, p_raw * scale);
        approx_eq(q, q_raw * scale);
        assert!(
            (p_raw / s_raw - p / s).abs() < 1e-9,
            "CPF should preserve power factor"
        );
    }

    #[test]
    fn inverter_under_capacity_no_clipping() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_priority = InverterPriority::Watt;
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let clipping = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        approx_eq(clipping, 0.0);
    }

    #[test]
    fn default_inverter_priority_is_active_power() {
        // The constructed default is Watt priority: active power is never
        // curtailed to hold vars. Battery and EV kVA clamps are
        // active-power-priority by contract, so a PV that defaults to Var
        // priority silently differs from the rest of the DER fleet: the
        // first apparent-power overload would curtail real generation to
        // hold reactive output no controller asked for.
        let (pv, _env) = make_inverter_pv(4000.0);
        assert_eq!(pv.inverter_priority, InverterPriority::Watt);
    }

    #[test]
    fn default_priority_preserves_real_power_through_an_overload() {
        // Behavioral witness for the default: with no configured priority
        // an apparent-power overload must preserve real power (Watt
        // priority), not curtail it to hold vars.
        let (mut pv, env) = make_inverter_pv(4000.0);
        pv.q_setpoint_var = Some(3000.0);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let (mut pv_unlimited, env_unlimited) = make_inverter_pv(6000.0);
        pv_unlimited.q_setpoint_var = Some(3000.0);
        let mut ports_unlimited = PortSlots::default();
        pv_unlimited
            .step(
                &env_unlimited,
                Duration::from_secs(60),
                &mut ports_unlimited,
            )
            .unwrap();
        let p_raw = pv_unlimited.telemetry().get(tk::AC_POWER_KW).unwrap();
        let p_expected = p_raw.min(4000.0);
        approx_eq(p, p_expected);
    }

    #[test]
    fn inverter_priority_zero_power_semantics_per_mode() {
        // The three modes' documented behavior at zero real power with a
        // reactive request that overloads the inverter (the modes only
        // diverge past the apparent-power rating: within it the request
        // passes unchanged), the shipped min-pf default 0.8 in force:
        // - Watt: the min-pf enforcement bounds Q against P; at P = 0 the
        //   bound is zero, so Q falls to zero with the real power.
        // - Var: the Q ceiling is proportional to P (|Q| <= |P| tan(acos(pf)));
        //   at P = 0 the ceiling is zero, so Q falls to zero with the real power.
        // - Cpf: the apparent power is scaled to the rating preserving the
        //   power factor, which at P = 0 delivers the full reactive request
        //   up to the rating (full Q at zero P, capped at S).
        let q_requested = 5000.0;
        let mut pv = make_inverter_pv(4000.0).0;
        pv.inverter_priority = InverterPriority::Watt;
        let (p_watt, q_watt) = pv.apply_inverter_limits(0.0, q_requested);
        approx_eq(p_watt, 0.0);
        approx_eq(q_watt, 0.0);

        pv.inverter_priority = InverterPriority::Var;
        let (p_var, q_var) = pv.apply_inverter_limits(0.0, q_requested);
        approx_eq(p_var, 0.0);
        approx_eq(q_var, 0.0);

        pv.inverter_priority = InverterPriority::Cpf;
        let (p_cpf, q_cpf) = pv.apply_inverter_limits(0.0, q_requested);
        approx_eq(p_cpf, 0.0);
        approx_eq(q_cpf, 4000.0);
    }

    // --- Control signal tests ---

    #[test]
    fn curtailment_percent_signal_reduces_output() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let cfg = config_single();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports_full = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports_full)
            .unwrap();
        let ac_full = pv.telemetry().get(tk::AC_POWER_KW).unwrap();

        pv.apply_control(&ControlSignal::CurtailmentPercent { percent: 50.0 })
            .unwrap();
        let mut ports_half = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports_half)
            .unwrap();
        let ac_half = pv.telemetry().get(tk::AC_POWER_KW).unwrap();

        assert!(
            (ac_half - ac_full * 0.5).abs() < 0.01,
            "50% curtailment: got {ac_half}, expected ~{}",
            ac_full * 0.5
        );
    }

    #[test]
    fn reactive_setpoint_signal_sets_q() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_min_pf = None;
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 1500.0);
    }

    /// PowerFactorSetpoint updates the displacement PF used for the baseline
    /// supplying-vars computation. A generating PV at the commanded pf < 1
    /// supplies vars, so bus Q = `-|P| · tan(acos(pf))` (negative). The
    /// setpoint also zeros any prior ReactiveSetpoint, re-engaging the PF
    /// baseline path.
    #[test]
    fn power_factor_setpoint_signal_computes_q() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_min_pf = None;
        pv.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.9 })
            .unwrap();
        // PowerFactorSetpoint must clear a prior ReactiveSetpoint so the PF
        // baseline path runs.
        assert_eq!(pv.q_setpoint_var, None);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let expected_q = -p * (0.9_f64.acos().tan());
        assert!(
            (q - expected_q).abs() < 1e-6,
            "q={q}, expected {expected_q} (negative = supplying)"
        );
        assert!(q < 0.0, "generating PV at pf<1 must supply vars (Q<0)");
        // Port, CoreOutput, and telemetry agree on the signed value.
        approx_eq(ports.electrical.reactive_power_var, q);
        approx_eq(pv.core_output().flows.reactive_power_var.expect("Some"), q);
    }

    /// §3.14 sign-pinning: baseline pf<1 generation produces negative bus Q
    /// (supplying vars) and the signed value is identical across port,
    /// CoreOutput, and telemetry. Also exercises the real dwelling-level
    /// `validate_port_core_electrical_consistency` validator against the
    /// equipment's own pre/post port snapshots — the same check the dwelling
    /// step runs in debug builds. This is the equipment-level mirror of the
    /// dwelling-level PV reactive test (extending the dwelling PV harness with
    /// a real pf<1 PV + weather/surfaces setup is not cheap; the validator is
    /// public and called directly here for an equivalent, stronger guarantee).
    #[test]
    fn pv_baseline_pf_supplies_vars_and_passes_port_core_validator() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(11);
        cfg.inverter_efficiency = Some(1.0);
        cfg.system_losses_fraction = Some(0.0);
        // Large enough that neither active clipping nor the kVA limit binds
        // (S needed at pf 0.9 is ~5.6 kVA), small enough that the DC-to-AC
        // ratio (5.0 / 6.0 ≈ 0.83) stays inside the accepted window.
        cfg.inverter_capacity_w = Some(6000.0);
        cfg.power_factor = Some(0.9);
        let cfg =
            EquipmentConfig::from_typed("PV Sign".to_string(), "PV".to_string(), cfg).unwrap();

        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        pv.inverter_min_pf = None; // isolate the PF baseline path from min-pf clamping

        let mut ports = PortSlots::default();
        let pre = ports.electrical; // Copy snapshot — all zeros before step
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step must succeed");

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q_telem = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let q_core = pv
            .core_output()
            .flows
            .reactive_power_var
            .expect("REACTIVE cap => CoreOutput Q Some");

        // Generating PV at pf<1 supplies vars → bus Q is negative.
        assert!(
            ac_w > 0.0,
            "test precondition: PV must be generating, got AC={ac_w}"
        );
        assert!(
            q_telem < 0.0,
            "baseline pf<1 must supply vars (Q<0), got {q_telem}"
        );
        let expected_q = -ac_w * (0.9_f64.acos().tan());
        approx_eq(q_telem, expected_q);

        // Unified convention: port == CoreOutput == telemetry (signed).
        approx_eq(ports.electrical.reactive_power_var, q_telem);
        approx_eq(q_core, q_telem);

        // Active power: port generation is negative; CoreOutput is Generation(+).
        approx_eq(ports.electrical.generation_power_w, -ac_w);
        assert!(matches!(
            pv.core_output().flows.electric_w,
            Some(ElectricPower::Generation(_))
        ));

        // The dwelling-level validator must accept the unified push.
        validate_port_core_electrical_consistency(
            pv.descriptor(),
            pv.core_output(),
            pre,
            &ports.electrical,
        )
        .expect("baseline pf<1 generation must satisfy the port/core consistency validator");
    }

    /// §3.14: a positive ReactiveSetpoint (absorbing) passes through
    /// as-commanded on every channel, and survives the consistency validator.
    #[test]
    fn pv_reactive_setpoint_positive_passthrough() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_min_pf = None;
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        let pre = ports.electrical;
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(
            q > 0.0,
            "positive ReactiveSetpoint must absorb (Q>0), got {q}"
        );
        approx_eq(q, 1500.0);
        approx_eq(ports.electrical.reactive_power_var, q);
        approx_eq(pv.core_output().flows.reactive_power_var.expect("Some"), q);
        validate_port_core_electrical_consistency(
            pv.descriptor(),
            pv.core_output(),
            pre,
            &ports.electrical,
        )
        .expect("positive ReactiveSetpoint must satisfy the consistency validator");
    }

    /// §3.14: a negative ReactiveSetpoint (supplying) passes through
    /// as-commanded on every channel, sign preserved through the inverter's
    /// Var-priority limiter, and survives the consistency validator.
    #[test]
    fn pv_reactive_setpoint_negative_passthrough() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_min_pf = None;
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: -1500.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        let pre = ports.electrical;
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(
            q < 0.0,
            "negative ReactiveSetpoint must supply (Q<0), got {q}"
        );
        approx_eq(q, -1500.0);
        approx_eq(ports.electrical.reactive_power_var, q);
        approx_eq(pv.core_output().flows.reactive_power_var.expect("Some"), q);
        validate_port_core_electrical_consistency(
            pv.descriptor(),
            pv.core_output(),
            pre,
            &ports.electrical,
        )
        .expect("negative ReactiveSetpoint must satisfy the consistency validator");
    }

    /// §3.14 control precedence: PowerFactorSetpoint zeros a prior
    /// ReactiveSetpoint so the PF baseline path re-engages (negative Q for
    /// generating PV at pf<1).
    #[test]
    fn pv_power_factor_setpoint_zeros_q_setpoint() {
        let (mut pv, env) = make_inverter_pv(6000.0);
        pv.inverter_min_pf = None;
        // First command an absorbing ReactiveSetpoint.
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .unwrap();
        assert_eq!(pv.q_setpoint_var, Some(1500.0));
        // Then a PowerFactorSetpoint must clear it and re-engage the PF path.
        pv.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.85 })
            .unwrap();
        assert_eq!(pv.q_setpoint_var, None);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let expected_q = -p * (0.85_f64.acos().tan());
        approx_eq(q, expected_q);
        assert!(
            q < 0.0,
            "PF baseline after PowerFactorSetpoint must supply vars"
        );
    }

    /// §3.14: inverter apparent-power limit clamps reactive magnitude for both
    /// signs (absorbing and supplying) while preserving the sign. With a large
    /// |Q| command and small P, |S| = sqrt(P²+Q²) must not exceed the inverter
    /// kVA rating.
    #[test]
    fn pv_inverter_clamps_reactive_both_signs() {
        for &q_cmd in &[8000.0_f64, -8000.0_f64] {
            let (mut pv, env) = make_inverter_pv(4000.0);
            pv.inverter_min_pf = None;
            pv.inverter_priority = InverterPriority::Var;
            pv.apply_control(&ControlSignal::ReactiveSetpoint { var: q_cmd })
                .unwrap();
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let p = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
            let s = (p * p + q * q).sqrt();
            assert!(
                s <= 4000.0 + 1e-6,
                "q_cmd={q_cmd}: |S|={s} must respect the inverter cap 4000 var"
            );
            // Sign preserved (|q| reduced from 8.0 kvar toward the cap).
            assert!(
                q.signum() == q_cmd.signum(),
                "q_cmd={q_cmd}: sign must be preserved, got q={q}"
            );
            assert!(
                q.abs() < 8000.0,
                "q_cmd={q_cmd}: |Q|={0} must be clamped below the 8 kvar command",
                q.abs()
            );
            // Unified convention still holds.
            approx_eq(ports.electrical.reactive_power_var, q);
            approx_eq(pv.core_output().flows.reactive_power_var.expect("Some"), q);
        }
    }

    #[test]
    fn inverter_priority_mode_signal_changes_mode() {
        let mut pv = PV::new(config_single());
        pv.apply_control(&ControlSignal::InverterPriorityMode {
            priority: InverterPriority::Watt,
        })
        .unwrap();
        assert_eq!(pv.inverter_priority, InverterPriority::Watt);
        pv.apply_control(&ControlSignal::InverterPriorityMode {
            priority: InverterPriority::Cpf,
        })
        .unwrap();
        assert_eq!(pv.inverter_priority, InverterPriority::Cpf);
    }

    // --- Telemetry field declarations test ---

    #[test]
    fn telemetry_fields_include_all_set_channels() {
        let pv = PV::new(config_single());
        let field_names: Vec<&str> = pv
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(field_names.contains(&tk::INVERTER_CLIPPING_KW));
        assert!(field_names.contains(&tk::REACTIVE_POWER_KVAR));
        assert!(field_names.contains(&tk::DC_POWER_KW));
        assert!(field_names.contains(&tk::AC_POWER_KW));
        assert!(field_names.contains(&tk::CURTAILMENT_KW));
        assert!(field_names.contains(&tk::PV_LUT_INTERP_METHOD));
        assert!(field_names.contains(&tk::PV_LUT_NN_FALLBACK_COUNT));
    }

    // --- New tests for issue fixes ---

    #[test]
    fn checkpoint_round_trip_includes_all_fields() {
        let mut pv = PV::new(config_single());
        pv.power_limit_w = Some(3.5);
        pv.curtailment_fraction = 0.25;
        pv.q_setpoint_var = Some(1.2);
        pv.inverter_priority = InverterPriority::Cpf;
        pv.power_factor = 0.85;

        let state = pv.save_state().unwrap();
        let mut restored = PV::new(config_single());
        restored.load_state(&state).unwrap();

        assert_eq!(restored.power_limit_w, Some(3.5));
        approx_eq(restored.curtailment_fraction, 0.25);
        assert_eq!(restored.q_setpoint_var, Some(1.2));
        assert_eq!(restored.inverter_priority, InverterPriority::Cpf);
        approx_eq(restored.power_factor, 0.85);

        // Double round-trip: serialized bytes must be identical.
        assert_eq!(state, restored.save_state().unwrap());
    }

    #[test]
    fn power_setpoint_stores_q_value() {
        let mut pv = PV::new(config_single());
        pv.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: Some(750.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        assert_eq!(pv.q_setpoint_var, Some(750.0));
    }

    #[test]
    fn var_priority_respects_absolute_kvar_ceiling() {
        let (mut pv, env) = make_inverter_pv(4000.0);
        pv.inverter_priority = InverterPriority::Var;
        pv.inverter_min_pf = Some(0.8);
        pv.q_setpoint_var = Some(3000.0);
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let q = pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let max_q_cap = 0.8_f64.acos().sin() * 4000.0;
        assert!(
            q <= max_q_cap + 1e-6,
            "Q={q} should not exceed absolute ceiling {max_q_cap}"
        );
        approx_eq(q, max_q_cap);
    }

    #[test]
    fn enforce_min_pf_returns_zero_q_at_zero_p() {
        let q = super::enforce_min_pf(0.0, 2.5, 0.8);
        approx_eq(q, 0.0);
    }

    #[test]
    fn system_losses_fraction_is_configurable() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let surfaces = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 1_000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];

        let cfg = config_single_with_losses(0.05);
        let env = env_with_surfaces_full(surfaces.clone(), 25.0, 1.0);
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        approx_eq(pv.system_losses_fraction, 0.05);

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let dc_5pct = pv.telemetry().get(tk::DC_POWER_KW).unwrap();

        // Compare with 20% losses.
        let cfg2 = config_single_with_losses(0.20);
        let mut pv2 = PV::new(cfg2.clone());
        pv2.init(&cfg2, &env).unwrap();
        let mut ports2 = PortSlots::default();
        pv2.step(&env, Duration::from_secs(60), &mut ports2)
            .unwrap();
        let dc_20pct = pv2.telemetry().get(tk::DC_POWER_KW).unwrap();

        // 5% losses should give more power than 20% losses.
        assert!(
            dc_5pct > dc_20pct,
            "5% losses ({dc_5pct}) should exceed 20% losses ({dc_20pct})"
        );
        // Ratio should be (1-0.05)/(1-0.20) = 0.95/0.80 = 1.1875
        let ratio = dc_5pct / dc_20pct;
        approx_eq(ratio, 0.95 / 0.80);
    }

    /// PowerSetpoint with active_power_w=2.0 must limit AC generation to ≤ 2.0 kW
    /// even when unconstrained physics would produce ~5 kW.
    #[test]
    fn power_setpoint_active_power_limits_generation() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        // 5 kW array at STC, no losses, inverter eff=1.0 → ~5 kW unconstrained.
        let mut cfg = base_pv_typed_config();
        cfg.inverter_efficiency = Some(1.0);
        cfg.system_losses_fraction = Some(0.0);
        let cfg =
            EquipmentConfig::from_typed("PV Setpoint".to_string(), "PV".to_string(), cfg).unwrap();

        // Use wind=1.0 and T_amb=25°C so T_cell = 25 + 1000*(45-20)/800 = 56.25°C.
        // Temperature derating is slight but the unconstrained AC output is well above 2 kW.
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        // Confirm unconstrained output is meaningfully above 2.0 kW.
        let mut ports_unconstrained = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports_unconstrained)
            .unwrap();
        let unconstrained_ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        assert!(
            unconstrained_ac > 2.0,
            "unconstrained AC power must be > 2.0 kW, got {unconstrained_ac}"
        );

        // Apply a PowerSetpoint limiting to 2.0 kW.
        pv.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports_limited = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports_limited)
            .unwrap();
        let limited_ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);

        assert!(
            limited_ac <= 2000.0 + 1e-6,
            "AC generation must be ≤ 2.0 kW after PowerSetpoint, got {limited_ac}"
        );
        // Port contribution must also respect the limit (negative = generation).
        assert!(
            -ports_limited.electrical.generation_power_w <= 2000.0 + 1e-3,
            "port generation_power_w must be ≤ 2000.0 W (2.0 kW), got {}",
            -ports_limited.electrical.generation_power_w
        );
    }

    /// Shading is immutable init configuration: a shaded PV restored from a
    /// v6 checkpoint after being reconstructed from the same typed config
    /// keeps its shaded stepping, and the checkpoint carries no shading
    /// state of its own.
    #[test]
    fn checkpoint_round_trip_preserves_shaded_stepping() {
        let mut cfg = base_pv_typed_config();
        cfg.shading = Some(PvShadingConfig::Fixed {
            annual_fraction: 0.5,
        });
        let config =
            EquipmentConfig::from_typed("PV Shaded".to_string(), "PV".to_string(), cfg).unwrap();
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let mut pv = PV::new(config.clone());
        pv.init(&config, &env).unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let expected_dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);

        let state = pv.save_state().unwrap();
        let mut restored = PV::new(config.clone());
        restored.init(&config, &env).unwrap();
        restored.load_state(&state).unwrap();
        let mut ports = PortSlots::default();
        restored
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert_eq!(
            restored
                .telemetry()
                .get(tk::DC_POWER_KW)
                .unwrap_or(0.0)
                .to_bits(),
            expected_dc.to_bits(),
            "a restored shaded PV must keep its shaded stepping"
        );
        approx_eq(
            restored.telemetry().get(tk::SHADING_FACTOR).unwrap_or(0.0),
            0.5,
        );
    }

    #[test]
    fn checkpoint_version_is_six_and_v5_blobs_are_refused() {
        assert_eq!(PV::checkpoint_version(), 6);
        let mut pv = PV::new(config_single());
        let mut blob = pv.save_state().expect("the state saves");
        blob[..4].copy_from_slice(&5u32.to_le_bytes());
        let err = pv.load_state(&blob).expect_err("a v5 blob is refused");
        let msg = err.to_string();
        assert!(msg.contains("blob=5"), "{msg}");
        assert!(msg.contains("expected=6"), "{msg}");
    }

    /// Verify that shading_factor telemetry is present and reflects the model.
    #[test]
    fn shading_factor_appears_in_telemetry() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let cfg = EquipmentConfig::from_typed(
            "PV Shading".to_string(),
            "PV".to_string(),
            PvConfig {
                equipment_id: Some(1),
                capacity_w: 5000.0,
                tilt_deg: Some(30.0),
                azimuth_deg: Some(180.0),
                surface_resolution_deg: Some(5.0),
                shading: Some(PvShadingConfig::Fixed {
                    annual_fraction: 0.20,
                }),
                ..base_pv_typed_config()
            },
        )
        .unwrap();

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        // Verify telemetry field exists and equals expected value (1.0 - 0.20 = 0.80)
        let shading_factor = pv.telemetry().get(tk::SHADING_FACTOR).unwrap_or(-1.0);
        approx_eq(shading_factor, 0.80);

        // Verify the field is declared in descriptor
        let field_names: Vec<&str> = pv
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(
            field_names.contains(&tk::SHADING_FACTOR),
            "shading_factor must be in telemetry_fields"
        );
    }

    /// 5 kW panels, 4 kW inverter at full irradiance: AC output must be capped
    /// at the inverter rating. Use cold ambient (-10 °C) to drive cell temp below
    /// 25 °C so temp derating boosts DC above 5 kW, well above the 4 kW cap.
    #[test]
    fn inverter_capacity_4kw_clips_5kw_panels() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(1);
        cfg.inverter_efficiency = Some(1.0);
        cfg.system_losses_fraction = Some(0.0);
        cfg.inverter_capacity_w = Some(4000.0);
        let cfg =
            EquipmentConfig::from_typed("PV 5kW/4kW inverter".to_string(), "PV".to_string(), cfg)
                .unwrap();

        // Cold ambient (-10 °C) keeps cell temp well below 25 °C, giving positive
        // temp derating so DC > nameplate 5 kW and definitely above the 4 kW cap.
        // wind=2 m/s: cell_temp ≈ -10 + 1000*(45-20)/800 * 9.5/(5.7+7.6) ≈ -10+17.9 = 7.9 °C
        // temp_derate = 1 + (-0.0047)*(7.9-25) ≈ 1.080 → DC ≈ 5.40 kW > 4 kW cap.
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            -10.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);
        let clipping_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap_or(0.0);

        // DC must exceed the 4 kW cap (cold boost ensures this).
        assert!(
            dc_w > 4.0,
            "DC power must exceed 4 kW at cold ambient to exercise clipping, got {dc_w:.3}"
        );
        // AC must be clamped at the 4 kW inverter rating.
        approx_eq(ac_w, 4000.0);
        // Clipping must be positive.
        assert!(
            clipping_w > 0.0,
            "inverter_clipping_w must be > 0, got {clipping_w:.3}"
        );
        // Port contribution must reflect the clamped value.
        approx_eq(ports.electrical.generation_power_w, -4000.0);
    }

    /// When `inverter_capacity_w` is None (the default), the system resolves
    /// to a 1:1 DC/AC ratio — total DC array capacity becomes the inverter
    /// rating. At cold ambient temperatures where DC power exceeds nameplate
    /// capacity, output must be clipped. This verifies that the default is no
    /// longer "no clipping."
    #[test]
    fn default_inverter_ratio_clips_cold_panels() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(1);
        cfg.inverter_efficiency = Some(1.0);
        cfg.system_losses_fraction = Some(0.0);
        // inverter_capacity_w stays None — tests the default 1:1 resolving.
        let cfg =
            EquipmentConfig::from_typed("PV default ratio".to_string(), "PV".to_string(), cfg)
                .unwrap();

        // Cold ambient (-10 °C, wind 2 m/s) pushes cell temp to ~14 °C,
        // giving positive temperature derating so DC (~5.25 kW) exceeds
        // the default inverter capacity (5.0 kW).
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            -10.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        // After init, inverter_capacity_w must be resolved to Some(total_dc).
        assert!(pv.inverter_capacity_w.is_some());
        assert!((pv.inverter_capacity_w.unwrap() - 5000.0).abs() < 1e-6);

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        let clipping_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap_or(0.0);

        // Default inverter capacity = total DC capacity (5.0 kW).
        assert!(ac_w <= 5000.0 + 1e-6, "AC {ac_w} exceeded the 5.0 kW cap");
        // Clipping must be positive (cold boost pushes DC above 5.0).
        assert!(
            clipping_w > 0.0,
            "inverter_clipping_w must be > 0, got {clipping_w:.3}"
        );
        approx_eq(ports.electrical.generation_power_w, -5000.0);
    }

    /// With `inverter_capacity_w = Some(3.0)` and total DC = 5.0 kW, AC
    /// output must be capped at the inverter rating. Cold ambient conditions
    /// ensure the unconstrained DC-derived AC well exceeds the 3 kW cap.
    #[test]
    fn inverter_3kw_caps_5kw_array() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(2);
        cfg.inverter_efficiency = Some(1.0);
        cfg.system_losses_fraction = Some(0.0);
        cfg.inverter_capacity_w = Some(3000.0);
        let cfg =
            EquipmentConfig::from_typed("PV 5kW/3kW".to_string(), "PV".to_string(), cfg).unwrap();

        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            -10.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0);
        let clipping_w = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap_or(0.0);

        // AC must be capped at the 3 kW inverter rating.
        approx_eq(ac_w, 3000.0);
        assert!(
            clipping_w > 0.0,
            "expected clipping with 3kW inverter, got {clipping_w:.3}"
        );
        approx_eq(ports.electrical.generation_power_w, -3000.0);
    }

    // --- T-0085: solar-position-aware LUT tests ---

    /// A LUT indexed on solar zenith must produce different AC power at
    /// different sun positions for the same horizontal irradiance inputs.
    /// This confirms that the solar-position axes are functional: PVWatts
    /// internally translates GHI/DNI/DHI to tilted-surface irradiance
    /// based on sun geometry, so entries at different zenith angles encode
    /// different POA-tilted→AC mappings.
    #[test]
    fn lut_solar_position_affects_power_output() {
        // Two entries at different zenith angles (same azimuth, same
        // irradiance/temperature) with different AC power — simulating
        // how PVWatts produces more POA at low zenith (sun overhead)
        // than at high zenith (sun near horizon).
        let lut = PvLut::from_raw(
            vec![20.0, 70.0], // zenith: low=overhead, high=near horizon
            vec![180.0],      // azimuth: due south
            vec![800.0],      // ghi
            vec![600.0],      // dni
            vec![200.0],      // dhi
            vec![25.0],       // temp
            vec![
                ([0, 0, 0, 0, 0, 0], 4.2), // zenith=20° → high POA → high power
                ([1, 0, 0, 0, 0, 0], 1.3), // zenith=70° → low POA → low power
            ],
        );

        // Query at exactly the entry points — interpolate returns the exact
        // entry value when the query matches a bracket point.
        let (power_overhead, _) = lut.interpolate(20.0, 180.0, 800.0, 600.0, 200.0, 25.0);
        let (power_horizon, _) = lut.interpolate(70.0, 180.0, 800.0, 600.0, 200.0, 25.0);

        approx_eq(power_overhead, 4.2);
        approx_eq(power_horizon, 1.3);
        assert!(
            power_overhead > power_horizon,
            "overhead zenith=20° power ({power_overhead:.2}) must exceed horizon zenith=70° power ({power_horizon:.2})"
        );
    }

    /// Integration test: the same LUT queried with identical horizontal
    /// irradiance (GHI=800, DNI=600, DHI=200, temp=25) but different
    /// solar geometries produces different AC power. This verifies the
    /// fix works end-to-end — the LUT no longer treats all sun positions
    /// identically.
    #[test]
    fn lut_different_solar_geometries_produce_different_power() {
        // Build a 4-entry LUT across two zenith values and two GHI values.
        // At zenith=20°, high GHI gives 5.0 kW, low GHI gives 0.5 kW.
        // At zenith=70°, high GHI gives 2.0 kW, low GHI gives 0.1 kW.
        let lut = PvLut::from_raw(
            vec![20.0, 70.0],
            vec![180.0],
            vec![200.0, 800.0],
            vec![150.0, 600.0],
            vec![50.0, 200.0],
            vec![25.0],
            vec![
                ([0, 0, 0, 0, 0, 0], 0.5), // zenith=20, GHI=200
                ([0, 0, 1, 1, 1, 0], 5.0), // zenith=20, GHI=800
                ([1, 0, 0, 0, 0, 0], 0.1), // zenith=70, GHI=200
                ([1, 0, 1, 1, 1, 0], 2.0), // zenith=70, GHI=800
            ],
        );

        // At GHI=800: zenith=20° → 5.0 kW, zenith=70° → 2.0 kW
        let (p_low, _) = lut.interpolate(20.0, 180.0, 800.0, 600.0, 200.0, 25.0);
        let (p_high, _) = lut.interpolate(70.0, 180.0, 800.0, 600.0, 200.0, 25.0);

        approx_eq(p_low, 5.0);
        approx_eq(p_high, 2.0);
        assert!(
            (p_low - p_high).abs() > 0.0,
            "zenith=20° power ({p_low:.2}) must differ from zenith=70° power ({p_high:.2})"
        );

        // Verify the difference exceeds 2% of the higher value — per the
        // ticket's acceptance threshold.
        let diff_pct = (p_low - p_high).abs() / p_low * 100.0;
        assert!(
            diff_pct > 2.0,
            "power difference {diff_pct:.1}% must exceed 2% threshold"
        );
    }

    /// CSV LUT files don't carry location metadata (Parquet file-level
    /// key-value metadata is Parquet-only). The loader defaults to
    /// lat=lon=0.0, which the invariant check emits a warning for.
    #[test]
    fn lut_csv_defaults_location_to_zero() {
        let (_dir, path) = temp_lut_path("pv_lut_no_meta", "csv");
        write_pv_lut_csv(&path, 2.5);
        let lut = PvLut::from_path(&path).expect("load csv lut");
        approx_eq(lut.latitude_deg(), 0.0);
        approx_eq(lut.longitude_deg(), 0.0);
    }

    // --- T-0086: LUT metadata-aware inverter efficiency & system losses ---

    /// LUT with SAM metadata (inv_eff=0.96, losses=0.14), HARES configured
    /// with the same values. The corrected LUT-path AC power must equal the
    /// raw LUT AC power (correction is a no-op when SAM values match HARES).
    #[test]
    fn lut_metadata_matching_values_produces_identity_correction() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        // LUT entry: zenith=30°, azimuth=180°, temp=25°C — at zero irradiance
        // so AC power = 0.0. Use a single entry for simplicity.
        // The correction math: AC_corrected = AC_lut / inv_eff / (1-losses) * (1-losses) * inv_eff
        // When SAM and HARES values match, this simplifies to AC_lut.
        let (_dir, path) = temp_lut_path("pv_lut_t0086_match", "parquet");
        let lut_ac = 3800.0; // W: the writer's column is the adapter's kW (3.80)
        write_pv_lut_parquet_with_meta(&path, lut_ac / 1000.0, 0.96, 0.14);

        let mut typed = base_pv_typed_config();
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(0.96);
        typed.system_losses_fraction = Some(0.14);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();

        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        // Weather must match LUT entry coordinates for exact hit.
        env.weather.solar_altitude_deg = 60.0; // zenith = 90-60 = 30
        env.weather.solar_azimuth_deg = 180.0;
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv");

        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0);
        // When SAM=HARES, corrected AC must equal the raw LUT AC.
        approx_eq(ac, lut_ac);
    }

    /// LUT with SAM metadata (inv_eff=0.96, losses=0.14), but HARES
    /// configured with different values (inverter_efficiency=0.90,
    /// system_losses_fraction=0.10). The corrected AC must match the
    /// algebraic expectation: AC_lut / SAM_inv_eff / (1-SAM_losses)
    /// * (1-HARES_losses) * HARES_inv_eff.
    #[test]
    fn lut_metadata_different_values_adjusts_output() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        let lu_ac = 3800.0; // W: the writer's column is the adapter's kW (3.80)
        let (_dir, path) = temp_lut_path("pv_lut_t0086_diff", "parquet");
        write_pv_lut_parquet_with_meta(&path, lu_ac / 1000.0, 0.96, 0.14);

        let mut typed = base_pv_typed_config();
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(0.90);
        typed.system_losses_fraction = Some(0.10);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();

        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        env.weather.solar_altitude_deg = 60.0;
        env.weather.solar_azimuth_deg = 180.0;
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv");

        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0);
        // Correction: dc_true = 3800 / 0.96 / (1-0.14) = 4598.8 W
        // dc_hares = 4598.8 * (1-0.10) = 4138.9 W
        // ac_hares = 4138.9 * 0.90 = 3725.0 W
        let expected_ac = lu_ac / 0.96 / (1.0 - 0.14) * (1.0 - 0.10) * 0.90;
        approx_eq(ac, expected_ac);
    }

    /// Legacy LUT (CSV, no metadata) falls back to pre-T-0086 behavior:
    /// DC = AC / HARES_inv_eff, and AC passes through unchanged.
    /// The output must match the old (pre-fix) computation.
    #[test]
    fn legacy_lut_no_metadata_falls_back_to_old_behavior() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        let (_dir, path) = temp_lut_path("pv_lut_t0086_legacy", "csv");
        write_pv_lut_csv(&path, 2.75);

        let mut typed = base_pv_typed_config();
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(0.96);
        let cfg = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), typed).unwrap();

        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        env.weather.solar_altitude_deg = 60.0;
        env.weather.solar_azimuth_deg = 180.0;

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).expect("init pv");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv");

        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0);
        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(-1.0);

        // Pre-T-0086 legacy math: AC = LUT AC, DC = AC / inv_eff.
        approx_eq(ac, 2750.0);
        approx_eq(dc, 2750.0 / 0.96);
    }

    /// Verify that the LUT metadata fields are correctly read from a
    /// Parquet file written with SAM configuration embedded.
    #[test]
    fn lut_parquet_reads_sam_metadata() {
        let (_dir, path) = temp_lut_path("pv_lut_t0086_read_meta", "parquet");
        write_pv_lut_parquet_with_meta(&path, 2.5, 0.92, 0.12);
        let lut = PvLut::from_path(&path).expect("load lut");
        approx_eq(lut.sam_inv_eff(), 0.92);
        approx_eq(lut.sam_losses(), 0.12);
    }

    /// CSV LUTs always default SAM metadata to zero (no key-value
    /// metadata support in CSV format).
    #[test]
    fn lut_csv_defaults_sam_metadata_to_zero() {
        let (_dir, path) = temp_lut_path("pv_lut_t0086_csv", "csv");
        write_pv_lut_csv(&path, 1.0);
        let lut = PvLut::from_path(&path).expect("load csv lut");
        approx_eq(lut.sam_inv_eff(), 0.0);
        approx_eq(lut.sam_losses(), 0.0);
    }

    /// Verify that the compute_direct_power helper produces results
    /// identical to the non-LUT path at STC with zero losses and unity
    /// inverter efficiency.
    #[test]
    fn compute_direct_power_matches_step_one_array() {
        let array = PvArray {
            tilt_deg: 30.0,
            azimuth_deg: 180.0,
            capacity_w: 5.0,
            noct_c: DEFAULT_NOCT_C,
            module_type: ModuleType::Standard,
            array_type: ArrayType::OpenRack,
            surface_id: Some(1),
            sam_lut_path: None,
            shading: ResolvedShading::default(),
            iam: ResolvedIam::default(),
            bifacial: ResolvedBifacial::default(),
            rear_surface_id: None,
            rear_shading: ResolvedShading::default(),
        };

        // At STC: irradiance=1000, temp=25, wind=1.0, losses=0, inv_eff=1.0
        let (dc, ac) = super::compute_direct_power(&array, 1000.0, 25.0, 1.0, 0.0, 1.0);

        // T_cell = 25 + 1000*(45-20)/800 = 25 + 31.25 = 56.25
        // temp_derate = 1 + (-0.0047)*(56.25-25) = 1 - 0.146875 = 0.853125
        // DC = 5.0 * 1.0 * 0.853125 = 4.265625 kW
        let t_cell = cell_temperature_noct_wind(25.0, 1000.0, DEFAULT_NOCT_C, 1.0);
        let derate = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell - 25.0);
        let expected_dc = 5.0 * derate;
        let expected_ac = expected_dc * 1.0;

        approx_eq(dc, expected_dc);
        approx_eq(ac, expected_ac);
    }

    // --- T-0087: ArrayType and NOCT default tests ---

    #[test]
    fn default_noct_c_matches_sam_open_rack() {
        // SAM PVWatts v8 `lib_pvwatts.h:26`: PVWATTS_INOCT = 45.0 + 273.15 [K].
        // HARES uses the open-rack default as the most common residential
        // configuration, matching SAM's array_type=0.
        approx_eq(DEFAULT_NOCT_C, 45.0);
    }

    #[test]
    fn array_type_noct_mapping_matches_sam() {
        // SAM PVWatts v8 `cmod_pvwattsv5.cpp:195-197`:
        //   array_type=0 (open rack)    → NOCT = 45°C
        //   array_type=1 (roof mount)   → NOCT = 49°C
        //   array_type=2 (insulated)    → NOCT = 49°C
        assert_eq!(ArrayType::OpenRack.noct_c(), 45.0);
        assert_eq!(ArrayType::RoofMounted.noct_c(), 49.0);
        assert_eq!(ArrayType::InsulatedBack.noct_c(), 49.0);
    }

    #[test]
    fn array_type_from_str_is_case_insensitive() {
        assert_eq!(
            ArrayType::from_str("OpenRack").unwrap(),
            ArrayType::OpenRack
        );
        assert_eq!(
            ArrayType::from_str("open_rack").unwrap(),
            ArrayType::OpenRack
        );
        assert_eq!(
            ArrayType::from_str("OPEN RACK").unwrap(),
            ArrayType::OpenRack
        );
        assert_eq!(
            ArrayType::from_str("RoofMounted").unwrap(),
            ArrayType::RoofMounted
        );
        assert_eq!(
            ArrayType::from_str("roof_mounted").unwrap(),
            ArrayType::RoofMounted
        );
        assert_eq!(
            ArrayType::from_str("ROOF MOUNTED").unwrap(),
            ArrayType::RoofMounted
        );
        assert_eq!(
            ArrayType::from_str("InsulatedBack").unwrap(),
            ArrayType::InsulatedBack
        );
        assert_eq!(
            ArrayType::from_str("insulated_back").unwrap(),
            ArrayType::InsulatedBack
        );
        assert_eq!(
            ArrayType::from_str("INSULATED BACK").unwrap(),
            ArrayType::InsulatedBack
        );
        assert!(ArrayType::from_str("unknown").is_err());
    }

    #[test]
    fn init_derives_noct_from_array_type() {
        // When noct_c is None and array_type is RoofMounted, the derived
        // NOCT should be 49°C (not the default 45°C).
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.noct_c = None;
        cfg.array_type = Some("roof_mounted".to_string());
        let cfg =
            EquipmentConfig::from_typed("PV Roof".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        assert_eq!(pv.arrays.len(), 1);
        assert_eq!(pv.arrays[0].noct_c, 49.0);
        assert_eq!(pv.arrays[0].array_type, ArrayType::RoofMounted);
    }

    #[test]
    fn explicit_noct_c_overrides_array_type() {
        // When both noct_c and array_type are set, explicit noct_c wins.
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.noct_c = Some(42.0);
        cfg.array_type = Some("roof_mounted".to_string());
        let cfg =
            EquipmentConfig::from_typed("PV Explicit".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        assert_eq!(pv.arrays.len(), 1);
        // Explicit noct_c should win, not the array_type-derived 49°C.
        assert_eq!(pv.arrays[0].noct_c, 42.0);
    }

    /// Regression: at STC (ambient=25°C, G=1000 W/m², wind=1 m/s) with
    /// OpenRack (NOCT=45°C), the cell temperature from the SAM-NOCT model
    /// should match 56.25°C within 0.5°C.
    ///
    /// SAM PVWatts v8: T_cell = T_amb + G/800 * (NOCT-20) at reference wind.
    /// OpenRack (NOCT=45°C): T_cell = 25 + 1000/800 * 25 = 56.25°C.
    #[test]
    fn open_rack_cell_temp_matches_sam_at_stc() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.noct_c = None;
        cfg.array_type = Some("OpenRack".to_string());
        cfg.equipment_id = Some(1);
        let cfg =
            EquipmentConfig::from_typed("PV OpenRack".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let cell_temp_c = pv.telemetry().get(tk::CELL_TEMP_C).unwrap_or(-1.0);
        // SAM PVWatts v8 OpenRack at STC: T_cell = 56.25°C
        let expected = 56.25;
        assert!(
            (cell_temp_c - expected).abs() < 0.5,
            "cell temp {cell_temp_c:.2}°C should be within 0.5°C of SAM OpenRack NOCT {expected}°C"
        );
    }

    /// PvLut with SAM array_type metadata uses the correct NOCT for cell
    /// temperature ancillary calculation in the LUT path.
    #[test]
    fn lut_array_type_metadata_drives_cell_temp() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 800.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            30.0,
        );
        env.weather.solar_altitude_deg = 60.0;
        env.weather.solar_azimuth_deg = 180.0;
        env.weather.wind_speed_m_s = 1.0;

        let (_dir, path) = temp_lut_path("pv_lut", "parquet");
        write_pv_lut_parquet_with_array_type(&path, 3.0, 0.96, 0.14, 1);

        let mut cfg = base_pv_typed_config();
        cfg.noct_c = Some(45.0); // OpenRack NOCT
        cfg.array_type = Some("OpenRack".to_string());
        cfg.sam_lut_path = Some(path.to_string_lossy().into_owned());
        cfg.inverter_efficiency = Some(1.0);
        let cfg =
            EquipmentConfig::from_typed("PV LUT AT".to_string(), "PV".to_string(), cfg).unwrap();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env)
            .expect("init pv lut with array_type metadata");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv lut with array_type metadata");

        // LUT has array_type=1 (RoofMounted, NOCT=49°C). The cell temp
        // ancillary should use 49°C, not the configured 45°C.
        let cell_temp_c = pv.telemetry().get(tk::CELL_TEMP_C).unwrap_or(-1.0);
        // At 30°C ambient, 800 W/m², wind=1.0:
        // NOCT=45 → T_cell = 30 + 800*(45-20)/800 = 55°C
        // NOCT=49 → T_cell = 30 + 800*(49-20)/800 = 59°C
        assert!(
            cell_temp_c > 57.0,
            "cell temp {cell_temp_c:.2}°C should reflect LUT RoofMounted NOCT (49°C), \
             not config OpenRack (45°C); expected > 57°C"
        );
    }

    /// Write a Parquet LUT with embedded SAM metadata including array_type.
    fn write_pv_lut_parquet_with_array_type(
        path: &std::path::Path,
        ac_power_kw: f64,
        sam_inv_eff: f64,
        sam_losses: f64,
        sam_array_type: u8,
    ) {
        use arrow::array::Float64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::ArrowWriter;
        use parquet::file::metadata::KeyValue;
        use parquet::file::properties::WriterProperties;

        let schema = std::sync::Arc::new(Schema::new(vec![
            Field::new("solar_zenith_deg", DataType::Float64, false),
            Field::new("solar_azimuth_deg", DataType::Float64, false),
            Field::new("ghi", DataType::Float64, false),
            Field::new("dni", DataType::Float64, false),
            Field::new("dhi", DataType::Float64, false),
            Field::new("temp_c", DataType::Float64, false),
            Field::new("ac_power_kw", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                std::sync::Arc::new(Float64Array::from(vec![30.0])),
                std::sync::Arc::new(Float64Array::from(vec![180.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![0.0])),
                std::sync::Arc::new(Float64Array::from(vec![25.0])),
                std::sync::Arc::new(Float64Array::from(vec![ac_power_kw])),
            ],
        )
        .expect("record batch");
        let file = std::fs::File::create(path).expect("create pv parquet lut");
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![
                KeyValue::new(
                    "harvest_lut_sam_inv_eff".to_string(),
                    format!("{}", sam_inv_eff),
                ),
                KeyValue::new(
                    "harvest_lut_sam_losses".to_string(),
                    format!("{}", sam_losses),
                ),
                KeyValue::new(
                    "harvest_lut_sam_array_type".to_string(),
                    format!("{}", sam_array_type),
                ),
            ]))
            .build();
        let mut writer = ArrowWriter::try_new(file, schema, Some(props)).expect("arrow writer");
        writer.write(&batch).expect("write parquet batch");
        writer.close().expect("close parquet writer");
    }

    // --- T-0107: LUT vs non-LUT parity with matching system_losses_fraction ---

    /// When HARES `system_losses_fraction` and `inverter_efficiency` match the
    /// SAM values embedded in the LUT metadata, both the LUT and non-LUT paths
    /// produce identical `dc_power_w` for the same array configuration at the
    /// same irradiance and temperature conditions.
    ///
    /// The test uses a synthetic Parquet LUT with one entry at STC-equivalent
    /// conditions (POA ≈ 1000 W/m², ambient=25°C, wind=1 m/s). The LUT's AC
    /// output is set to what the non-LUT path computes at these conditions, so
    /// the LUT correction is a no-op (identity) and both paths converge.
    #[test]
    fn lut_non_lut_parity_matching_losses() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        // STC-like conditions. Use wind=1.0 so wind correction factor is 1.0,
        // making the NOCT formula identical to the basic model:
        //   T_cell = 25 + 1000*(45-20)/800 = 56.25°C
        //   temp_derate = 1 + (-0.0047)*(56.25-25) = 0.853125
        //   DC_no_losses = 5.0 * 1.0 * 0.853125 = 4.265625 kW
        //   DC = 4.265625 * (1-0.14) = 3.6684375 kW
        //   AC = 3.6684375 * 0.96 = 3.5217 kW
        let capacity_w = 5000.0;
        let sam_losses = 0.14;
        let sam_inv_eff = 0.96;
        let hares_losses = sam_losses;
        let hares_inv_eff = sam_inv_eff;
        let ambient_c = 25.0;

        let t_cell = cell_temperature_noct_wind(ambient_c, 1000.0, DEFAULT_NOCT_C, 1.0);
        let derate = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell - 25.0);
        let expected_dc_no_losses = capacity_w * derate; // 4265.625
        let expected_dc = expected_dc_no_losses * (1.0 - hares_losses); // 3.6684375
        let expected_ac = expected_dc * hares_inv_eff;

        // LUT AC output at the matching coordinates: set to expected_ac so
        // the LUT correction is identity.
        let (_dir, path) = temp_lut_path("pv_lut_t0107_parity", "parquet");
        // The writer's column is the adapter's kW; the W value converts.
        write_pv_lut_parquet_with_meta(&path, expected_ac / 1000.0, sam_inv_eff, sam_losses);

        // Non-LUT PV: no LUT path, confirms baseline.
        let cfg_no_lut = EquipmentConfig::from_typed(
            "PV NoLUT".to_string(),
            "PV".to_string(),
            PvConfig {
                equipment_id: Some(1),
                capacity_w,
                tilt_deg: Some(30.0),
                azimuth_deg: Some(180.0),
                attached_boundary_id: None,
                module_type: Some("Standard".to_string()),
                noct_c: Some(DEFAULT_NOCT_C),
                system_losses_fraction: Some(hares_losses),
                inverter_efficiency: Some(hares_inv_eff),
                surface_resolution_deg: Some(5.0),
                ..base_pv_typed_config()
            },
        )
        .unwrap();
        let mut pv_no_lut = PV::new(cfg_no_lut.clone());
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        pv_no_lut.init(&cfg_no_lut, &env).unwrap();
        let mut ports = PortSlots::default();
        pv_no_lut
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        let dc_no_lut = pv_no_lut.telemetry().get(tk::DC_POWER_KW).unwrap();
        approx_eq(dc_no_lut, expected_dc);

        // LUT PV: same config plus LUT path.
        let mut cfg_lut = base_pv_typed_config();
        cfg_lut.equipment_id = Some(2);
        cfg_lut.capacity_w = capacity_w;
        cfg_lut.system_losses_fraction = Some(hares_losses);
        cfg_lut.inverter_efficiency = Some(hares_inv_eff);
        cfg_lut.sam_lut_path = Some(path.to_string_lossy().into_owned());
        let cfg_lut =
            EquipmentConfig::from_typed("PV LUT".to_string(), "PV".to_string(), cfg_lut).unwrap();

        // Weather must match LUT entry coordinates: zenith=30 (altitude=60),
        // azimuth=180, GHI=DNI=DHI=0 (LUT has a single entry at these coords).
        // The LUT skips the non-LUT power formula and returns AC directly.
        let mut env_lut = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0, // non-zero for cell temp ancillary calc
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        env_lut.weather.solar_altitude_deg = 60.0; // zenith = 30
        env_lut.weather.solar_azimuth_deg = 180.0;
        env_lut.weather.ghi_w_m2 = 0.0;
        env_lut.weather.dni_w_m2 = 0.0;
        env_lut.weather.dhi_w_m2 = 0.0;

        let mut pv_lut = PV::new(cfg_lut.clone());
        pv_lut.init(&cfg_lut, &env_lut).unwrap();
        let mut ports_lut = PortSlots::default();
        pv_lut
            .step(&env_lut, Duration::from_secs(60), &mut ports_lut)
            .unwrap();
        let dc_lut = pv_lut.telemetry().get(tk::DC_POWER_KW).unwrap();

        // The LUT path should produce the same DC power as the non-LUT path
        // because the LUT metadata correction is a no-op when SAM and HARES
        // parameters match.
        approx_eq(dc_lut, dc_no_lut);
    }

    /// Regression: when system_losses_fraction is changed from the PVWatts
    /// default (0.14) but the LUT encodes the default losses, both paths
    /// still produce consistent DC because the correction un-derates and
    /// re-derates.
    #[test]
    fn lut_non_lut_consistency_with_custom_losses() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        let capacity_w = 5000.0;
        let sam_losses = 0.14;
        let sam_inv_eff = 0.96;
        let hares_losses = 0.05; // custom, different from SAM default
        let hares_inv_eff = 0.92; // custom, different from SAM default
        let ambient_c = 25.0;

        // Non-LUT path: what the direct formula produces with custom losses.
        let t_cell = cell_temperature_noct_wind(ambient_c, 1000.0, DEFAULT_NOCT_C, 1.0);
        let derate = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell - 25.0);
        let dc_no_losses = capacity_w * derate;
        let expected_dc = dc_no_losses * (1.0 - hares_losses);

        // Compute what the LUT's raw AC would be if SAM uses default losses.
        // SAM: AC_lut = DC_no_losses * (1 - sam_losses) * sam_inv_eff
        let ac_lut = dc_no_losses * (1.0 - sam_losses) * sam_inv_eff;

        // LUT-path correction: dc_true = AC_lut / sam_inv_eff / (1 - sam_losses)
        //                    = dc_no_losses
        // HARES DC = dc_true * (1 - hares_losses) = dc_no_losses * (1 - 0.05)
        // This should exactly match the non-LUT path.

        let (_dir, path) = temp_lut_path("pv_lut_t0107_custom", "parquet");
        // The writer's column is the adapter's kW; the W value converts.
        write_pv_lut_parquet_with_meta(&path, ac_lut / 1000.0, sam_inv_eff, sam_losses);

        // LUT PV.
        let mut cfg_lut = base_pv_typed_config();
        cfg_lut.equipment_id = Some(2);
        cfg_lut.capacity_w = capacity_w;
        cfg_lut.system_losses_fraction = Some(hares_losses);
        cfg_lut.inverter_efficiency = Some(hares_inv_eff);
        cfg_lut.sam_lut_path = Some(path.to_string_lossy().into_owned());
        let cfg_lut =
            EquipmentConfig::from_typed("PV LUT".to_string(), "PV".to_string(), cfg_lut).unwrap();

        let mut env_lut = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        env_lut.weather.solar_altitude_deg = 60.0;
        env_lut.weather.solar_azimuth_deg = 180.0;
        env_lut.weather.ghi_w_m2 = 0.0;
        env_lut.weather.dni_w_m2 = 0.0;
        env_lut.weather.dhi_w_m2 = 0.0;

        let mut pv_lut = PV::new(cfg_lut.clone());
        pv_lut.init(&cfg_lut, &env_lut).unwrap();
        let mut ports_lut = PortSlots::default();
        pv_lut
            .step(&env_lut, Duration::from_secs(60), &mut ports_lut)
            .unwrap();
        let dc_lut = pv_lut.telemetry().get(tk::DC_POWER_KW).unwrap();

        approx_eq(dc_lut, expected_dc);
    }

    /// Verify that `dc_power_kw_before_losses` is populated correctly in
    /// both LUT and non-LUT paths. The field is internal to `step_one_array`
    /// so verification is indirect: final `dc_power_w` is checked against
    /// the expected formula. In the non-LUT path `before_losses` equals
    /// `capacity * POA/STC * temp_derate`; in the LUT path it equals
    /// `ac_lut / sam_inv_eff / (1 - sam_losses)`, the raw DC recovered
    /// before HARES' `system_losses_fraction` is applied.
    #[test]
    fn dc_power_kw_before_losses_populated() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        let ambient_c = 25.0;

        let t_cell = cell_temperature_noct_wind(ambient_c, 1000.0, DEFAULT_NOCT_C, 1.0);
        let derate = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell - 25.0);
        let expected_dc_no_losses = 5000.0 * derate;
        let expected_dc = expected_dc_no_losses * (1.0 - DEFAULT_SYSTEM_LOSSES_FRACTION);

        // Non-LUT path: before_losses should equal expected_dc_no_losses,
        // and final DC = expected_dc_no_losses * (1 - DEFAULT_SYSTEM_LOSSES_FRACTION).
        let cfg_no_lut = config_single();
        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        let mut pv_no_lut = PV::new(cfg_no_lut.clone());
        pv_no_lut.init(&cfg_no_lut, &env).unwrap();
        let mut ports = PortSlots::default();
        pv_no_lut
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        let dc_final = pv_no_lut.telemetry().get(tk::DC_POWER_KW).unwrap();
        approx_eq(dc_final, expected_dc);

        // LUT path: the LUT's AC output encodes SAM's default losses and
        // inverter efficiency. The LUT metadata-aware correction recovers
        // dc_true = ac_lut / sam_inv_eff / (1 - sam_losses) which should
        // equal expected_dc_no_losses when the LUT AC matches the non-LUT
        // path formula. dc_before_losses is set to dc_true, and final DC
        // = dc_true * (1 - hares_losses) = expected_dc.
        let sam_losses = DEFAULT_SYSTEM_LOSSES_FRACTION;
        let sam_inv_eff = DEFAULT_INVERTER_EFFICIENCY;
        let ac_lut = expected_dc_no_losses * (1.0 - sam_losses) * sam_inv_eff;
        let (_dir, path) = temp_lut_path("pv_lut_before_losses", "parquet");
        // The writer's column is the adapter's kW; the W value converts.
        write_pv_lut_parquet_with_meta(&path, ac_lut / 1000.0, sam_inv_eff, sam_losses);

        let mut cfg_lut = base_pv_typed_config();
        cfg_lut.equipment_id = Some(2);
        cfg_lut.sam_lut_path = Some(path.to_string_lossy().into_owned());
        let cfg_lut =
            EquipmentConfig::from_typed("PV LUT".to_string(), "PV".to_string(), cfg_lut).unwrap();

        let mut env_lut = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        env_lut.weather.solar_altitude_deg = 60.0; // zenith = 30
        env_lut.weather.solar_azimuth_deg = 180.0;
        env_lut.weather.ghi_w_m2 = 0.0;
        env_lut.weather.dni_w_m2 = 0.0;
        env_lut.weather.dhi_w_m2 = 0.0;

        let mut pv_lut = PV::new(cfg_lut.clone());
        pv_lut.init(&cfg_lut, &env_lut).unwrap();
        let mut ports_lut = PortSlots::default();
        pv_lut
            .step(&env_lut, Duration::from_secs(60), &mut ports_lut)
            .unwrap();
        let dc_lut = pv_lut.telemetry().get(tk::DC_POWER_KW).unwrap();
        approx_eq(dc_lut, expected_dc);
    }

    // --- T-0108: Soiling reconciliation tests ---

    /// When the Kimber soiling model is active, the PVWatts static soiling
    /// component (2%) is removed from `system_losses_fraction`. With 3% Kimber
    /// soiling (soiling_ratio=0.97) and effective losses of 0.12 (14%-2%),
    /// the DC power should closely match what 1.0 soiling_ratio and 14%
    /// losses produce. The slight difference arises because soiling reduces
    /// irradiance before cell-temperature calc, while losses derate DC after.
    #[test]
    fn soiling_reconciliation_produces_equivalent_dc_power() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let surfaces = vec![SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2: 1_000.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];
        let env = env_with_surfaces_full(surfaces.clone(), 25.0, 1.0);

        // PV A: no soiling, system_losses = 0.14, effective = 0.14
        let cfg_a = config_single();
        let mut pv_a = PV::new(cfg_a.clone());
        pv_a.init(&cfg_a, &env).unwrap();
        // Ensure no soiling is active.
        pv_a.soiling_config = None;
        pv_a.soiling_state = None;
        pv_a.effective_system_losses_fraction = pv_a.system_losses_fraction;

        let irr_a = env
            .weather
            .solar_irradiance
            .iter()
            .find(|e| e.surface_id == sid)
            .unwrap();
        let out_a = pv_a
            .step_one_array(
                &env,
                irr_a,
                &pv_a.arrays[0],
                1.0,
                ShadingFactors::UNSHADED,
                0,
            )
            .expect("the non-LUT harvest succeeds");
        let dc_a = out_a.dc_power_w;

        // PV B: soiling active, system_losses = 0.14, effective = 0.12
        let cfg_b = config_single();
        let mut pv_b = PV::new(cfg_b.clone());
        pv_b.init(&cfg_b, &env).unwrap();
        // Simulate soiling reconciliation.
        pv_b.soiling_config = Some(super::soiling::SoilingConfig::default());
        pv_b.effective_system_losses_fraction =
            (pv_b.system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0);

        let irr_b = env
            .weather
            .solar_irradiance
            .iter()
            .find(|e| e.surface_id == sid)
            .unwrap();
        let out_b = pv_b
            .step_one_array(
                &env,
                irr_b,
                &pv_b.arrays[0],
                0.97,
                ShadingFactors::UNSHADED,
                0,
            )
            .expect("the non-LUT harvest succeeds");
        let dc_b = out_b.dc_power_w;

        // Both should produce DC within a 2% relative tolerance: the layered
        // application (irradiance-level soiling vs DC-level loss) produces a
        // small non-linear difference (~0.7% at 3% soiling).
        let ratio = dc_b / dc_a;
        assert!(
            (ratio - 1.0).abs() < 0.02,
            "DC power with Kimber soiling (ratio=0.97, eff_losses=0.12) = {dc_b:.6} kW \
             vs baseline (ratio=1.0, eff_losses=0.14) = {dc_a:.6} kW, ratio={ratio:.6}"
        );
    }

    /// When soiling config is active, effective_system_losses_fraction must equal
    /// system_losses_fraction minus the PVWatts static soiling component (0.02).
    #[test]
    fn effective_losses_reduced_when_soiling_active() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        // No soiling: effective_losses = system_losses_fraction
        let cfg = config_single();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        approx_eq(
            pv.effective_system_losses_fraction,
            pv.system_losses_fraction,
        );

        // With soiling: effective_losses = system_losses_fraction - 0.02
        pv.soiling_config = Some(super::soiling::SoilingConfig::default());
        pv.effective_system_losses_fraction =
            (pv.system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0);
        approx_eq(
            pv.effective_system_losses_fraction,
            DEFAULT_SYSTEM_LOSSES_FRACTION - PVWATTS_SOILING_COMPONENT,
        );
    }

    /// `init_typed()` with a soiling config constructs soiling state.
    #[test]
    fn init_typed_with_soiling_config_constructs_soiling_state() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let mut typed_cfg = base_pv_typed_config();
        typed_cfg.soiling = Some(super::soiling::SoilingConfig::default());
        let cfg =
            EquipmentConfig::from_typed("PV Soiling".to_string(), "PV".to_string(), typed_cfg)
                .unwrap();

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        assert!(pv.soiling_config.is_some(), "soiling_config should be Some");
        assert!(pv.soiling_state.is_some(), "soiling_state should be Some");
        assert!(
            pv.effective_system_losses_fraction < pv.system_losses_fraction,
            "effective losses should be reduced when soiling is active"
        );
    }

    /// `init_typed()` without soiling config leaves soiling state None.
    #[test]
    fn init_typed_without_soiling_config_leaves_soiling_state_none() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        let cfg = config_single();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        assert!(pv.soiling_config.is_none(), "soiling_config should be None");
        assert!(pv.soiling_state.is_none(), "soiling_state should be None");
        assert!(
            (pv.effective_system_losses_fraction - pv.system_losses_fraction).abs() < 1e-12,
            "effective losses should equal system losses when soiling is inactive"
        );
    }

    /// The PVWatts soiling component constant (0.02) matches the documented
    /// 2% soiling loss in the PVWatts v5 default breakdown.
    #[test]
    fn soiling_component_matches_pvwatts_default_breakdown() {
        // PVWatts v5 default losses product:
        // 0.98 * 0.97 * 0.98 * 0.98 * 0.995 * 0.985 * 0.99 * 0.97 ≈ 0.8603
        // So 1 - product ≈ 0.1397 ≈ 14%.
        // The soiling component alone: 1 - 0.98 = 0.02.
        approx_eq(PVWATTS_SOILING_COMPONENT, 0.02);
        approx_eq(1.0 - PVWATTS_SOILING_COMPONENT, 0.98);
    }

    // --- T-0422: SAM LUT path soiling at DC level ---

    /// Output-preservation: verifies that the restructured LUT-path DC-side
    /// soiling computation produces algebraically consistent results for the
    /// current scalar-only LUT metadata format. For `sam_inv_eff` and
    /// `sam_losses` as single f64 scalars (the only format HARES LUTs
    /// currently carry — see lut.rs:105-106, sam_pv.py:316), the DC-side
    /// reordering is mathematically equivalent to the pre-fix AC-side
    /// multiplication. This test documents the equivalence and would break if
    /// the algebraic structure of the correction diverges from the no-soiling
    /// DC recovery path. It does not catch a behavioral front-regression from
    /// a hypothetical part-load efficiency curve — no such curve exists in the
    /// current LUT format, so no behavioral regression test is constructible
    /// for that defect class at this time.
    #[test]
    fn lut_path_soiling_dc_power_algebraically_consistent() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        let capacity_w = 5000.0;
        let sam_losses = 0.14;
        let sam_inv_eff = 0.96;

        // At STC without soiling, compute expected raw DC.
        let t_cell = cell_temperature_noct_wind(25.0, 1000.0, DEFAULT_NOCT_C, 1.0);
        let derate = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell - 25.0);
        let dc_no_losses_expected = capacity_w * derate;
        // SAM would produce AC = dc_no_losses * (1 - sam_losses) * sam_inv_eff
        let ac_lut = dc_no_losses_expected * (1.0 - sam_losses) * sam_inv_eff;

        let (_dir, path) = temp_lut_path("pv_lut_t0422_soiling_dc", "parquet");
        // The writer's column is the adapter's kW; the W value converts.
        write_pv_lut_parquet_with_meta(&path, ac_lut / 1000.0, sam_inv_eff, sam_losses);

        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(1);
        cfg.capacity_w = uom::si::f64::Power::new::<uom::si::power::kilowatt>(capacity_w)
            .get::<uom::si::power::watt>();
        cfg.system_losses_fraction = Some(0.0);
        cfg.inverter_efficiency = Some(1.0);
        cfg.sam_lut_path = Some(path.to_string_lossy().into_owned());
        let cfg = EquipmentConfig::from_typed("PV LUT Soiling".to_string(), "PV".to_string(), cfg)
            .unwrap();

        let mut env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );
        env.weather.solar_altitude_deg = 60.0; // zenith = 30
        env.weather.solar_azimuth_deg = 180.0;
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        // Override effective losses to 0 so dc_power_w = dc_soiled directly.
        pv.effective_system_losses_fraction = 0.0;

        let irr = env
            .weather
            .solar_irradiance
            .iter()
            .find(|e| e.surface_id == sid)
            .unwrap();

        // 10% soiling (ratio = 0.90), no shading.
        let soil_ratio = 0.90;
        let output = pv
            .step_one_array(
                &env,
                irr,
                &pv.arrays[0],
                soil_ratio,
                ShadingFactors::UNSHADED,
                0,
            )
            .expect("the LUT harvest succeeds");

        assert!(output.lut_path_active, "must use LUT path");
        let dc = output.dc_power_w;
        let dc_before = output.dc_power_kw_before_losses;

        // dc_before_losses should equal dc (losses = 0.0) and reflect soiling.
        approx_eq(dc, dc_before);

        // Raw DC from LUT AC (no soiling) * soiling = expected DC.
        // SAM's AC encodes dc_no_losses * (1 - 0.14) * 0.96.
        // T-0086 correction: dc_no_losses = ac_lut / 0.96 / 0.86.
        // dc_soiled = dc_no_losses * 0.90 * 1.0, dc_power_w = dc_soiled (losses=0).
        let dc_no_losses = ac_lut / sam_inv_eff / (1.0 - sam_losses);
        let expected_dc = dc_no_losses * soil_ratio;
        approx_eq(dc, expected_dc);

        // invariant: dc_power_w reflects DC-side soiling.
        assert!(
            dc <= dc_no_losses * soil_ratio + 1e-12,
            "dc_power_w ({dc:.6}) must be <= dc_no_losses * soiling_ratio ({:.6})",
            dc_no_losses * soil_ratio,
        );
        assert!(
            dc < dc_no_losses,
            "dc_power_w ({dc:.6}) must be < un-soiled dc_no_losses ({dc_no_losses:.6})"
        );

        // AC output at eff=1.0, losses=0.0: AC = DC = dc_no_losses * soil * shade.
        let expected_ac = expected_dc;
        approx_eq(output.ac_power_w, expected_ac);

        // Cell temp uses soiling-reduced irradiance — verify it's consistent.
        let irr_no_soiling = 1000.0; // direct=1000, diffuse=0, reflected=0
        let irr_soiled = irr_no_soiling * soil_ratio;
        let expected_cell_temp = cell_temperature_noct_wind(25.0, irr_soiled, DEFAULT_NOCT_C, 1.0);
        approx_eq(output.irradiance_w_m2, irr_soiled);
        approx_eq(output.cell_temp_c, expected_cell_temp);
    }

    /// Commutativity-preservation: verifies that LUT and non-LUT (PVWatts)
    /// paths produce identical `dc_power_w` and `ac_power_w` for the same
    /// irradiance, soiling ratio, and a constant-efficiency inverter (eff =
    /// 1.0, losses = 0.0). The commutativity property ((DC × S) × inv_eff =
    /// (DC × inv_eff) × S for constant inv_eff) is satisfied by both the
    /// pre-fix AC-side and post-restructure DC-side soiling placements, so
    /// this test passes against both. It is an output-preservation test, not
    /// a behavioral regression test for the defect T-0422 was opened to close
    /// — that defect class requires a part-load efficiency curve which the
    /// current scalar-only LUT format cannot represent (see T-0422 Known
    /// Limitations, citing lut.rs:105-106 and sam_pv.py:316).
    #[test]
    fn lut_and_non_lut_paths_agree_for_constant_efficiency_under_soiling() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");
        let capacity_w = 5000.0;
        let hares_losses = 0.0;
        let hares_inv_eff = 1.0;
        let sam_losses = 0.14;
        let sam_inv_eff = 0.96;
        let ambient_c = 25.0;
        let soil_ratio = 0.85;

        // --- Non-LUT (PVWatts) path ---
        let mut pv_no_lut_cfg = base_pv_typed_config();
        pv_no_lut_cfg.equipment_id = Some(1);
        pv_no_lut_cfg.system_losses_fraction = Some(hares_losses);
        pv_no_lut_cfg.inverter_efficiency = Some(hares_inv_eff);
        let cfg_no_lut = EquipmentConfig::from_typed(
            "PV NoLUT Soiling".to_string(),
            "PV".to_string(),
            pv_no_lut_cfg,
        )
        .unwrap();

        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );

        let mut pv_no_lut = PV::new(cfg_no_lut.clone());
        pv_no_lut.init(&cfg_no_lut, &env).unwrap();
        pv_no_lut.effective_system_losses_fraction = hares_losses;

        let irr = env
            .weather
            .solar_irradiance
            .iter()
            .find(|e| e.surface_id == sid)
            .unwrap();
        let out_no_lut = pv_no_lut
            .step_one_array(
                &env,
                irr,
                &pv_no_lut.arrays[0],
                soil_ratio,
                ShadingFactors::UNSHADED,
                0,
            )
            .expect("the non-LUT harvest succeeds");
        let ac_no_lut = out_no_lut.ac_power_w;
        let dc_no_lut = out_no_lut.dc_power_w;

        // --- LUT path ---
        // The LUT AC must encode the same DC as the non-LUT path at the
        // soiling-reduced cell temperature so that both paths produce
        // identical AC (commutativity test). SAM's NOCT model matches
        // HARES', so we compute the cell temp at the soiled irradiance
        // and set the LUT AC to represent that DC state.
        //
        // Non-LUT cell temp: T_cell(POA * soil) = T_amb + POA*soil*(NOCT-20)/800
        // We encode: AC_lut = DC_at_this_temp * (1-sam_losses) * sam_inv_eff
        let t_cell_soiled =
            cell_temperature_noct_wind(ambient_c, 1000.0 * soil_ratio, DEFAULT_NOCT_C, 1.0);
        let derate_soiled = 1.0 + DEFAULT_GAMMA_PER_C * (t_cell_soiled - 25.0);
        let target_dc_no_losses = capacity_w * (1000.0 / 1000.0) * derate_soiled;
        let ac_lut = target_dc_no_losses * (1.0 - sam_losses) * sam_inv_eff;
        let (_dir, path) = temp_lut_path("pv_lut_t0422_parity", "parquet");
        // The writer's column is the adapter's kW; the W value converts.
        write_pv_lut_parquet_with_meta(&path, ac_lut / 1000.0, sam_inv_eff, sam_losses);

        let mut cfg_lut = base_pv_typed_config();
        cfg_lut.equipment_id = Some(2);
        cfg_lut.capacity_w = capacity_w;
        cfg_lut.system_losses_fraction = Some(hares_losses);
        cfg_lut.inverter_efficiency = Some(hares_inv_eff);
        cfg_lut.sam_lut_path = Some(path.to_string_lossy().into_owned());
        let cfg_lut =
            EquipmentConfig::from_typed("PV LUT Soiling".to_string(), "PV".to_string(), cfg_lut)
                .unwrap();

        let mut env_lut = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            ambient_c,
            1.0,
        );
        env_lut.weather.solar_altitude_deg = 60.0; // zenith = 30
        env_lut.weather.solar_azimuth_deg = 180.0;
        env_lut.weather.ghi_w_m2 = 0.0;
        env_lut.weather.dni_w_m2 = 0.0;
        env_lut.weather.dhi_w_m2 = 0.0;

        let mut pv_lut = PV::new(cfg_lut.clone());
        pv_lut.init(&cfg_lut, &env_lut).unwrap();
        // Override system_losses_fraction to match the non-LUT path.
        pv_lut.effective_system_losses_fraction = hares_losses;

        let irr_lut = env_lut
            .weather
            .solar_irradiance
            .iter()
            .find(|e| e.surface_id == sid)
            .unwrap();
        let out_lut = pv_lut
            .step_one_array(
                &env_lut,
                irr_lut,
                &pv_lut.arrays[0],
                soil_ratio,
                ShadingFactors::UNSHADED,
                0,
            )
            .expect("the LUT harvest succeeds");
        let ac_lut_path = out_lut.ac_power_w;
        let dc_lut_path = out_lut.dc_power_w;

        assert!(out_lut.lut_path_active, "must use LUT path");

        // For constant-efficiency inverter (eff=1.0, losses=0.0), both paths
        // produce the same AC output (commutativity). The LUT entry encodes
        // the same cell temperature as the non-LUT path by using the soiled
        // irradiance for the SAM NOCT calculation.
        approx_eq(ac_lut_path, ac_no_lut);
        approx_eq(dc_lut_path, dc_no_lut);
    }

    // --- T-0556: LUT-path inverter efficiency correctness ---

    /// When `PvConfig.inverter_efficiency` is set to a non-default value
    /// (e.g. 0.97 instead of SAM's default 0.96) and the LUT was generated
    /// with the same `inv_eff`, the LUT-path correction must produce correct
    /// DC and AC power — no double-application or under-application of
    /// inverter efficiency.
    ///
    /// LUT AC output (3.0 kW) embeds `sam_inv_eff = 0.97`. The correction
    /// recovers DC: `dc = 3.0 / 0.97 / (1 - 0.14) * (1 - 0.14) = 3.0 / 0.97`,
    /// then re-applies HARES efficiency: `ac = dc * 0.97 = 3.0`.
    #[test]
    fn lut_path_produces_correct_dc_power_with_non_default_efficiency() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).expect("surface id");

        let sam_inv_eff = 0.97;
        let sam_losses = 0.14;
        let lut_ac = 3000.0; // W: the writer's column is the adapter's kW (3.0)
        let hares_inv_eff = 0.97;
        let hares_losses = 0.14;

        let (_dir, path) = temp_lut_path("pv_lut_t0556_nondefault", "parquet");
        write_pv_lut_parquet_with_meta(&path, lut_ac / 1000.0, sam_inv_eff, sam_losses);

        let mut typed = base_pv_typed_config();
        typed.equipment_id = Some(55);
        typed.sam_lut_path = Some(path.to_string_lossy().into_owned());
        typed.inverter_efficiency = Some(hares_inv_eff);
        typed.system_losses_fraction = Some(hares_losses);
        let cfg =
            EquipmentConfig::from_typed("PV T-0556".to_string(), "PV".to_string(), typed).unwrap();

        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        env.weather.solar_altitude_deg = 60.0; // zenith = 30
        env.weather.solar_azimuth_deg = 180.0;
        env.weather.ghi_w_m2 = 0.0;
        env.weather.dni_w_m2 = 0.0;
        env.weather.dhi_w_m2 = 0.0;

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env)
            .expect("init pv with non-default efficiency LUT");
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step pv");

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(-1.0);
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0);

        // AC must equal the raw LUT AC (no double-application of inv_eff).
        approx_eq(ac, lut_ac);
        // DC must equal raw AC divided by inv_eff (with losses cancelling).
        // dc = lut_ac / sam_inv_eff / (1 - sam_losses) * (1 - hares_losses)
        //    = lut_ac / 0.97 / 0.86 * 0.86 = lut_ac / 0.97
        let expected_dc = lut_ac / sam_inv_eff;
        approx_eq(dc, expected_dc);
    }

    /// The non-LUT path must still apply `self.inverter_efficiency` to
    /// convert DC power to AC power. This verifies the non-LUT path is
    /// unchanged by the T-0556 fix (which only affects the LUT path).
    #[test]
    fn non_lut_path_still_applies_inverter_efficiency() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();

        let mut cfg = base_pv_typed_config();
        cfg.equipment_id = Some(56);
        cfg.inverter_efficiency = Some(0.97);
        cfg.system_losses_fraction = Some(0.05);
        let cfg =
            EquipmentConfig::from_typed("PV NonLUT".to_string(), "PV".to_string(), cfg).unwrap();

        let env = env_with_surfaces_full(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 1_000.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
            1.0,
        );

        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();

        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(-1.0);
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(-1.0);

        // Non-LUT: AC = DC * inverter_efficiency.
        let expected_ac = dc * 0.97;
        approx_eq(ac, expected_ac);
        assert!(ac > 0.0, "PV must produce positive AC under STC");
        assert!(
            dc > ac,
            "DC ({dc}) must be > AC ({ac}) when inverter_efficiency < 1.0"
        );
    }

    #[test]
    fn dbg_inv() {
        let _r = make_inverter_pv(4000.0);
        eprintln!("DBG ok");
    }

    // -- Typed shading runtime behavior. --

    /// A horizon obstruction below the configured elevation blocks the direct
    /// beam without zeroing the sky-diffuse and ground-reflected irradiance.
    #[test]
    fn horizon_shading_blocks_beam_without_zeroing_diffuse() {
        let sid = surface_id_for_orientation(90.0, 180.0, 5.0).unwrap();
        let surface = |direct_w_m2: f64| SurfaceIrradiance {
            surface_id: sid,
            direct_w_m2,
            diffuse_w_m2: 120.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 1.4,
        };
        let shading = PvShadingConfig::Horizon {
            points: vec![(180.0, 30.0)],
            sky_view_factor: None,
            ground_view_factor: None,
        };
        let shaded_config = EquipmentConfig::from_typed(
            "PV Vertical Shaded".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 400.0,
                tilt_deg: Some(90.0),
                azimuth_deg: Some(180.0),
                shading: Some(shading.clone()),
                ..base_pv_typed_config()
            },
        )
        .unwrap();
        let unshaded_config = EquipmentConfig::from_typed(
            "PV Vertical Unshaded".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 400.0,
                tilt_deg: Some(90.0),
                azimuth_deg: Some(180.0),
                ..base_pv_typed_config()
            },
        )
        .unwrap();

        // The sun sits below the 30 degree horizon at azimuth 180.
        let sun_below_horizon = |direct_w_m2: f64| {
            let mut env = env_with_surfaces(vec![surface(direct_w_m2)], 20.0);
            env.weather.solar_altitude_deg = 10.0;
            env.weather.solar_azimuth_deg = 180.0;
            env
        };
        let step_ac = |config: &EquipmentConfig, env: &EnvironmentState| {
            let mut pv = PV::new(config.clone());
            pv.init(config, env).unwrap();
            let mut ports = PortSlots::default();
            pv.step(env, Duration::from_secs(60), &mut ports).unwrap();
            (
                pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0),
                pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap_or(0.0),
            )
        };

        let env = sun_below_horizon(500.0);
        let (shaded_ac, shaded_irradiance) = step_ac(&shaded_config, &env);
        let (unshaded_ac, _) = step_ac(&unshaded_config, &env);
        let (zero_direct_ac, zero_direct_irradiance) =
            step_ac(&shaded_config, &sun_below_horizon(0.0));

        assert!(
            shaded_ac > 0.0,
            "diffuse plus ground-reflected irradiance must still yield power"
        );
        assert!(
            shaded_ac < unshaded_ac,
            "a blocked beam must lower output against the unshaded control"
        );
        // The blocked beam contributes exactly nothing: the same shaded array
        // with zero direct irradiance produces identical irradiance and power.
        assert_eq!(
            shaded_irradiance.to_bits(),
            zero_direct_irradiance.to_bits(),
            "a blocked beam must contribute exactly zero irradiance"
        );
        approx_eq(shaded_ac, zero_direct_ac);
    }

    #[test]
    fn geometric_view_factor_overrides_scale_their_own_components() {
        let sid = surface_id_for_orientation(90.0, 180.0, 5.0).unwrap();
        let mut env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 500.0,
                diffuse_w_m2: 120.0,
                reflected_w_m2: 40.0,
                angle_of_incidence_rad: 1.4,
            }],
            20.0,
        );
        env.weather.solar_altitude_deg = 10.0;
        env.weather.solar_azimuth_deg = 180.0;
        let cfg = EquipmentConfig::from_typed(
            "PV View Factors".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 400.0,
                tilt_deg: Some(90.0),
                azimuth_deg: Some(180.0),
                shading: Some(PvShadingConfig::Horizon {
                    points: vec![(180.0, 30.0)],
                    sky_view_factor: Some(0.5),
                    ground_view_factor: Some(0.25),
                }),
                ..base_pv_typed_config()
            },
        )
        .unwrap();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        let mut ports = PortSlots::default();
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            pv.telemetry().get(tk::IRRADIANCE_W_M2),
            Some(120.0 * 0.5 + 40.0 * 0.25),
            "the blocked beam contributes nothing and each view factor scales only its component"
        );
        assert!(pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0) > 0.0);
    }

    /// Lumped `Fixed`/`Monthly` shading on the non-LUT PVWatts path matches
    /// direct scalar multiplication by `1.0 - fraction`, with no POA-weighted
    /// division drift.
    #[test]
    fn lumped_shading_matches_direct_scalar_scaling_on_the_non_lut_path() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let fraction = 0.15;
        let (direct_w_m2, diffuse_w_m2, reflected_w_m2) = (700.0, 130.0, 40.0);
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2,
                diffuse_w_m2,
                reflected_w_m2,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );

        for shading in [
            PvShadingConfig::Fixed {
                annual_fraction: fraction,
            },
            PvShadingConfig::Monthly {
                fractions: [fraction; 12],
            },
        ] {
            let cfg = EquipmentConfig::from_typed(
                "PV NonLUT Lumped Shading".to_string(),
                "PV".to_string(),
                PvConfig {
                    shading: Some(shading.clone()),
                    ..base_pv_typed_config()
                },
            )
            .unwrap();
            let mut pv = PV::new(cfg.clone());
            pv.init(&cfg, &env).unwrap();
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

            // The irradiance is the summed POA times exactly `1.0 - fraction`.
            let expected_irradiance =
                (direct_w_m2 + diffuse_w_m2 + reflected_w_m2).max(0.0) * 1.0 * (1.0 - fraction);
            let (expected_dc, expected_ac) = super::compute_direct_power(
                &pv.arrays[0],
                expected_irradiance,
                env.weather.outdoor_temp_c,
                env.weather.wind_speed_m_s,
                pv.effective_system_losses_fraction,
                pv.inverter_efficiency,
            );
            assert_eq!(
                pv.telemetry()
                    .get(tk::IRRADIANCE_W_M2)
                    .unwrap_or(0.0)
                    .to_bits(),
                expected_irradiance.to_bits(),
                "{shading:?} must scale the summed POA by the exact scalar factor"
            );
            assert_eq!(
                pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0).to_bits(),
                expected_dc.to_bits(),
                "{shading:?} must produce the directly scaled DC power"
            );
            assert_eq!(
                pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0).to_bits(),
                expected_ac.to_bits(),
                "{shading:?} must produce the directly scaled AC power"
            );
        }
    }

    /// Lumped `Fixed`/`Monthly` shading scales the SAM LUT's recovered DC by
    /// the exact scalar factor, with no POA-weighted division drift.
    #[test]
    fn lumped_shading_scales_sam_lut_dc_by_the_exact_scalar_factor() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let fraction = 0.15;
        let sam_inv_eff = 0.96;
        let sam_losses = 0.14;
        let (_dir, path) = temp_lut_path("pv_lut_lumped_shading", "parquet");
        write_pv_lut_parquet_with_meta(&path, 3.0, sam_inv_eff, sam_losses);

        for shading in [
            PvShadingConfig::Fixed {
                annual_fraction: fraction,
            },
            PvShadingConfig::Monthly {
                fractions: [fraction; 12],
            },
        ] {
            let mut env = env_with_surfaces(
                vec![SurfaceIrradiance {
                    surface_id: sid,
                    direct_w_m2: 900.0,
                    diffuse_w_m2: 100.0,
                    reflected_w_m2: 20.0,
                    angle_of_incidence_rad: 0.0,
                }],
                25.0,
            );
            env.weather.solar_altitude_deg = 60.0;
            env.weather.solar_azimuth_deg = 180.0;

            let cfg = EquipmentConfig::from_typed(
                "PV LUT Lumped Shading".to_string(),
                "PV".to_string(),
                PvConfig {
                    sam_lut_path: Some(path.to_string_lossy().into_owned()),
                    shading: Some(shading.clone()),
                    ..base_pv_typed_config()
                },
            )
            .unwrap();
            let mut pv = PV::new(cfg.clone());
            pv.init(&cfg, &env).unwrap();
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);

            let lut = pv.luts_by_surface.get(&sid).expect("the LUT loads");
            let (raw_lut_ac_w, _) = lut.interpolate(30.0, 180.0, 0.0, 0.0, 0.0, 25.0);
            let dc_no_losses = raw_lut_ac_w.max(0.0) / sam_inv_eff / (1.0 - sam_losses).max(1e-9);
            // The recovered DC is scaled by exactly `1.0 - fraction`, never a
            // POA-weighted ratio.
            let expected_dc =
                dc_no_losses * 1.0 * (1.0 - fraction) * (1.0 - pv.effective_system_losses_fraction);
            assert_eq!(
                dc.to_bits(),
                expected_dc.to_bits(),
                "{shading:?} must scale the recovered SAM LUT DC by the exact scalar factor"
            );
        }
    }

    /// Geometric shading (`Obstruction` and `Horizon`) scales the SAM LUT's
    /// recovered DC by `soiling_ratio * effective_poa_factor`.
    #[test]
    fn geometric_shading_scales_sam_lut_dc_by_effective_poa() {
        let sid = surface_id_for_orientation(90.0, 180.0, 5.0).unwrap();
        let sam_inv_eff = 0.96;
        let sam_losses = 0.14;
        let (_dir, path) = temp_lut_path("pv_lut_geometric_shading", "parquet");
        write_pv_lut_parquet_with_meta(&path, 3.0, sam_inv_eff, sam_losses);

        for shading in [
            PvShadingConfig::Obstruction {
                azimuth_deg: 180.0,
                elevation_deg: 30.0,
                width_deg: 180.0,
                sky_view_factor: None,
                ground_view_factor: None,
            },
            PvShadingConfig::Horizon {
                points: vec![(180.0, 30.0)],
                sky_view_factor: None,
                ground_view_factor: None,
            },
        ] {
            let mut env = env_with_surfaces(
                vec![SurfaceIrradiance {
                    surface_id: sid,
                    direct_w_m2: 900.0,
                    diffuse_w_m2: 100.0,
                    reflected_w_m2: 20.0,
                    angle_of_incidence_rad: 0.0,
                }],
                25.0,
            );
            env.weather.solar_altitude_deg = 10.0;
            env.weather.solar_azimuth_deg = 180.0;

            let cfg = EquipmentConfig::from_typed(
                "PV LUT Geometric Shading".to_string(),
                "PV".to_string(),
                PvConfig {
                    capacity_w: 400.0,
                    tilt_deg: Some(90.0),
                    azimuth_deg: Some(180.0),
                    sam_lut_path: Some(path.to_string_lossy().into_owned()),
                    shading: Some(shading.clone()),
                    ..base_pv_typed_config()
                },
            )
            .unwrap();
            let mut pv = PV::new(cfg.clone());
            pv.init(&cfg, &env).unwrap();
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap_or(0.0);

            let factors = pv.arrays[0].shading.factors(10.0, 180.0, 6);
            let effective = factors.effective_poa_factor(900.0, 100.0, 20.0);
            let lut = pv.luts_by_surface.get(&sid).expect("the LUT loads");
            let (raw_lut_ac_w, _) = lut.interpolate(30.0, 180.0, 0.0, 0.0, 0.0, 25.0);
            let dc_no_losses = raw_lut_ac_w.max(0.0) / sam_inv_eff / (1.0 - sam_losses).max(1e-9);
            let expected_dc =
                dc_no_losses * 1.0 * effective * (1.0 - pv.effective_system_losses_fraction);
            assert_eq!(
                dc.to_bits(),
                expected_dc.to_bits(),
                "{shading:?} must scale the recovered SAM LUT DC by the effective POA factor"
            );
        }
    }

    /// Multi-array shading: a per-array override wins, an absent block
    /// inherits the system-level fallback, and an explicit `model: none`
    /// opts out. `tk::SHADING_FACTOR` is the capacity-weighted mean.
    #[test]
    fn multi_array_shading_inherits_and_honors_opt_out() {
        let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 700.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
            25.0,
        );
        let array_spec = |capacity_w: f64, shading: Option<PvShadingConfig>| PvArraySpec {
            capacity_w,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: Some(DEFAULT_NOCT_C),
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading,
            iam: None,
            bifacial: None,
        };
        let build = |array0: Option<PvShadingConfig>,
                     array1: Option<PvShadingConfig>,
                     system: Option<PvShadingConfig>| {
            EquipmentConfig::from_typed(
                "PV Multi Shading".to_string(),
                "PV".to_string(),
                PvConfig {
                    capacity_w: 4000.0,
                    arrays: Some(vec![array_spec(3000.0, array0), array_spec(1000.0, array1)]),
                    shading: system,
                    ..base_pv_typed_config()
                },
            )
            .unwrap()
        };
        let shaded_step = |config: &EquipmentConfig| {
            let mut pv = PV::new(config.clone());
            pv.init(config, &env).unwrap();
            let mut ports = PortSlots::default();
            pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            (
                pv.telemetry().get(tk::SHADING_FACTOR).unwrap_or(0.0),
                pv.telemetry().get(tk::AC_POWER_KW).unwrap_or(0.0),
            )
        };

        let half = || {
            Some(PvShadingConfig::Fixed {
                annual_fraction: 0.5,
            })
        };
        let opt_out = || Some(PvShadingConfig::None {});

        // array0 inherits 0.5, array1 opts out: (3000*0.5 + 1000*1.0) / 4000.
        let (mixed, mixed_ac) = shaded_step(&build(None, opt_out(), half()));
        approx_eq(mixed, 0.625);
        // Both arrays inherit 0.5.
        let (all_shaded, all_shaded_ac) = shaded_step(&build(None, None, half()));
        approx_eq(all_shaded, 0.5);
        // No system fallback, array1 opts out: both unshaded.
        let (unshaded, unshaded_ac) = shaded_step(&build(None, opt_out(), None));
        approx_eq(unshaded, 1.0);
        // array0 overrides to 0.2, array1 inherits 0.5:
        // (3000*0.8 + 1000*0.5) / 4000.
        let (overridden, overridden_ac) = shaded_step(&build(
            Some(PvShadingConfig::Fixed {
                annual_fraction: 0.2,
            }),
            None,
            half(),
        ));
        approx_eq(overridden, 0.725);

        assert!(unshaded > overridden && overridden > mixed && mixed > all_shaded);
        // The capacity-weighted factor tracks the stepped generation.
        assert!(
            unshaded_ac > overridden_ac && overridden_ac > mixed_ac && mixed_ac > all_shaded_ac
        );
    }

    /// `PV::step` performs zero heap allocations with geometric shading
    /// active. The crate's test build installs the workspace counting
    /// allocator, so the delta between two reads is the exact allocation
    /// count of the steps between them.
    #[test]
    fn stepping_a_shaded_pv_allocates_nothing() {
        let sid = surface_id_for_orientation(90.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(
            vec![SurfaceIrradiance {
                surface_id: sid,
                direct_w_m2: 0.0,
                diffuse_w_m2: 120.0,
                reflected_w_m2: 40.0,
                angle_of_incidence_rad: 1.4,
            }],
            20.0,
        );
        let cfg = EquipmentConfig::from_typed(
            "PV Alloc".to_string(),
            "PV".to_string(),
            PvConfig {
                capacity_w: 400.0,
                tilt_deg: Some(90.0),
                azimuth_deg: Some(180.0),
                shading: Some(PvShadingConfig::Horizon {
                    points: vec![(180.0, 30.0)],
                    sky_view_factor: None,
                    ground_view_factor: None,
                }),
                ..base_pv_typed_config()
            },
        )
        .unwrap();
        let mut pv = PV::new(cfg.clone());
        pv.init(&cfg, &env).unwrap();
        let mut ports = PortSlots::default();

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        assert_eq!(after, before, "PV::step must not allocate");
    }

    // --- Active optical harvest, part-load inverter, export cap, bifacial ---

    fn front_surface_id(cfg: &PvConfig) -> u32 {
        cfg.array_orientations("PV South")
            .expect("the front orientation resolves")[0]
            .surface_id
    }

    fn sunny_front(surface_id: u32) -> SurfaceIrradiance {
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: 800.0,
            diffuse_w_m2: 100.0,
            reflected_w_m2: 50.0,
            angle_of_incidence_rad: 0.5,
        }
    }

    fn dim_front(surface_id: u32) -> SurfaceIrradiance {
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: 10.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }
    }

    fn very_sunny_front(surface_id: u32) -> SurfaceIrradiance {
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: 1600.0,
            diffuse_w_m2: 150.0,
            reflected_w_m2: 50.0,
            angle_of_incidence_rad: 0.5,
        }
    }

    fn rear_surface(surface_id: u32) -> SurfaceIrradiance {
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: 300.0,
            diffuse_w_m2: 80.0,
            reflected_w_m2: 40.0,
            angle_of_incidence_rad: 0.3,
        }
    }

    fn initialized_pv(cfg: PvConfig, surfaces: Vec<SurfaceIrradiance>) -> (PV, EnvironmentState) {
        let config =
            EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(surfaces, 25.0);
        let mut pv = PV::new(config.clone());
        pv.init(&config, &env).expect("PV initializes");
        (pv, env)
    }

    fn step_once(pv: &mut PV, env: &EnvironmentState) -> PortSlots {
        let mut ports = PortSlots::default();
        pv.step(env, Duration::from_secs(900), &mut ports)
            .expect("the step succeeds");
        ports
    }

    fn declared_field_count(pv: &PV, key: &str) -> usize {
        pv.descriptor()
            .telemetry_fields
            .iter()
            .filter(|field| field.name.as_ref() == key)
            .count()
    }

    fn sandia_model() -> PvInverterModelConfig {
        PvInverterModelConfig::Sandia {
            p_dc0_w: 5200.0,
            p_s0_w: 100.0,
            c0_per_w: -2e-6,
        }
    }

    fn tabulated_model() -> PvInverterModelConfig {
        PvInverterModelConfig::Tabulated {
            points: vec![(0.2, 0.94), (1.0, 0.96)],
            p_s0_w: Some(100.0),
            p_dc_rated_w: None,
        }
    }

    fn part_load_config(model: PvInverterModelConfig, export_limit_w: Option<f64>) -> PvConfig {
        let mut cfg = base_pv_typed_config();
        cfg.inverter_efficiency = None;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.inverter_model = Some(model);
        cfg.export_limit_w = export_limit_w;
        cfg
    }

    fn opposite_surface_config(bifaciality_factor: f64) -> PvConfig {
        let mut cfg = base_pv_typed_config();
        cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
            bifaciality_factor,
            rear_obstruction_factor: 1.0,
        });
        cfg
    }

    #[test]
    fn active_iam_variants_attenuate_the_front_and_publish_the_factor() {
        let variants = [
            PvIamConfig::MartinRuiz { a_r: 0.16 },
            PvIamConfig::Physical {
                n: 1.526,
                k_per_m: 4.0,
                thickness_m: 0.002,
            },
            PvIamConfig::Tabulated {
                points: vec![(0.0, 1.0), (60.0, 0.9)],
            },
        ];

        let mut base_cfg = base_pv_typed_config();
        base_cfg.iam = None;
        let base_sid = front_surface_id(&base_cfg);
        let (mut base, env) = initialized_pv(base_cfg, vec![sunny_front(base_sid)]);
        step_once(&mut base, &env);
        let base_irradiance = base.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
        assert_eq!(
            base.telemetry().get(tk::IAM_FACTOR),
            None,
            "no IAM_FACTOR channel without an active modifier"
        );

        for iam in variants {
            let mut cfg = base_pv_typed_config();
            cfg.iam = Some(iam.clone());
            let sid = front_surface_id(&cfg);
            let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
            step_once(&mut pv, &env);
            let factor = pv
                .telemetry()
                .get(tk::IAM_FACTOR)
                .unwrap_or_else(|| panic!("{iam:?} must register IAM_FACTOR"));
            assert!(
                factor > 0.0 && factor < 1.0,
                "{iam:?} must attenuate the front: factor {factor}"
            );
            let irradiance = pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
            assert!(
                irradiance < base_irradiance,
                "{iam:?} must lower the front POA: {irradiance} vs {base_irradiance}"
            );
        }
    }

    #[test]
    fn iam_factor_is_the_capacity_weighted_iam_ratio() {
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        let sid = front_surface_id(&cfg);
        let front = sunny_front(sid);
        let (mut pv, env) = initialized_pv(cfg, vec![front.clone()]);
        step_once(&mut pv, &env);

        let tilt = 30.0_f64.to_radians();
        let pre = front.direct_w_m2 + front.diffuse_w_m2 + front.reflected_w_m2;
        let post = front.direct_w_m2 * iam.beam(front.angle_of_incidence_rad)
            + front.diffuse_w_m2 * iam.diffuse(tilt)
            + front.reflected_w_m2 * iam.ground(tilt);
        approx_eq(pv.telemetry().get(tk::IAM_FACTOR).unwrap(), post / pre);
    }

    #[test]
    fn a_per_array_none_opt_out_leaves_the_array_unattenuated() {
        fn multi(second_iam: Option<PvIamConfig>) -> PvConfig {
            let spec = |capacity_w, iam: Option<PvIamConfig>| PvArraySpec {
                capacity_w,
                tilt_deg: Some(30.0),
                azimuth_deg: Some(180.0),
                module_type: None,
                noct_c: None,
                array_type: None,
                sam_lut_path: None,
                attached_boundary_id: None,
                shading: None,
                iam,
                bifacial: None,
            };
            PvConfig {
                capacity_w: 4000.0,
                arrays: Some(vec![spec(3000.0, None), spec(1000.0, second_iam)]),
                iam: Some(PvIamConfig::MartinRuiz { a_r: 0.16 }),
                ..base_pv_typed_config()
            }
        }

        let active = multi(None);
        let sid = front_surface_id(&active);
        let (mut all_active, env) = initialized_pv(active, vec![sunny_front(sid)]);
        step_once(&mut all_active, &env);
        let all_factor = all_active.telemetry().get(tk::IAM_FACTOR).unwrap();

        let (mut mixed, env) =
            initialized_pv(multi(Some(PvIamConfig::None {})), vec![sunny_front(sid)]);
        step_once(&mut mixed, &env);
        let mixed_factor = mixed.telemetry().get(tk::IAM_FACTOR).unwrap();
        assert!(
            mixed_factor > all_factor && mixed_factor < 1.0,
            "the opted-out array stays at unity: {mixed_factor} vs {all_factor}"
        );
        approx_eq(mixed_factor, 0.75 * all_factor + 0.25);
    }

    #[test]
    fn a_per_array_bifacial_opt_out_excludes_its_rear_harvest() {
        let spec = |bifacial| PvArraySpec {
            capacity_w: 2000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: None,
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading: None,
            iam: None,
            bifacial,
        };
        let mut cfg = base_pv_typed_config();
        cfg.capacity_w = 4000.0;
        cfg.arrays = Some(vec![spec(None), spec(Some(PvBifacialConfig::None {}))]);
        cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 1.0,
        });
        let front_sid = front_surface_id(&cfg);
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let (mut pv, env) =
            initialized_pv(cfg, vec![sunny_front(front_sid), rear_surface(rear_sid)]);

        step_once(&mut pv, &env);

        assert_eq!(pv.pv_orientations().len(), 3);
        approx_eq(pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(), 210.0);
        approx_eq(
            pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
            950.0 + 0.8 * 210.0,
        );
    }

    #[test]
    fn opposite_surface_bifacial_splits_the_electrical_and_thermal_planes() {
        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let front = sunny_front(front_sid);
        let rear = rear_surface(rear_sid);

        let mut mono_cfg = base_pv_typed_config();
        mono_cfg.bifacial = None;
        let (mut mono, env) = initialized_pv(mono_cfg, vec![front.clone(), rear.clone()]);
        step_once(&mut mono, &env);
        assert_eq!(mono.telemetry().get(tk::REAR_IRRADIANCE_W_M2), None);

        let (mut bifacial, env) = initialized_pv(opposite_surface_config(0.8), vec![front, rear]);
        step_once(&mut bifacial, &env);

        let rear_poa = bifacial.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
        assert!(rear_poa > 0.0, "the rear harvest produces a rear POA");
        let g_elec = bifacial.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
        let g_front = mono.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
        approx_eq(g_elec, g_front + 0.8 * rear_poa);
        let expected_cell_temp = cell_temperature_noct_wind(
            env.weather.outdoor_temp_c,
            g_front + rear_poa,
            DEFAULT_NOCT_C,
            env.weather.wind_speed_m_s,
        );
        approx_eq(
            bifacial.telemetry().get(tk::CELL_TEMP_C).unwrap(),
            expected_cell_temp,
        );
        assert!(
            bifacial.telemetry().get(tk::CELL_TEMP_C).unwrap()
                > mono.telemetry().get(tk::CELL_TEMP_C).unwrap(),
            "the thermal plane absorbs the unweighted rear"
        );
        assert!(
            bifacial.telemetry().get(tk::DC_POWER_KW).unwrap()
                > mono.telemetry().get(tk::DC_POWER_KW).unwrap()
        );
    }

    #[test]
    fn opposite_surface_applies_the_rear_iam_and_shading() {
        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let front = sunny_front(front_sid);
        let rear = rear_surface(rear_sid);

        let (mut unshaded, env) = initialized_pv(
            opposite_surface_config(0.8),
            vec![front.clone(), rear.clone()],
        );
        step_once(&mut unshaded, &env);
        let unshaded_rear = unshaded.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();

        let mut iam_cfg = opposite_surface_config(0.8);
        iam_cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        let (mut with_iam, env) = initialized_pv(iam_cfg, vec![front.clone(), rear.clone()]);
        step_once(&mut with_iam, &env);
        let iam_rear = with_iam.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
        assert!(
            iam_rear < unshaded_rear,
            "the rear IAM attenuates the rear: {iam_rear} vs {unshaded_rear}"
        );

        let mut shade_cfg = opposite_surface_config(0.8);
        shade_cfg.shading = Some(PvShadingConfig::Fixed {
            annual_fraction: 0.5,
        });
        let (mut shaded, env) = initialized_pv(shade_cfg, vec![front, rear]);
        step_once(&mut shaded, &env);
        let shaded_rear = shaded.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
        approx_eq(shaded_rear, 0.5 * unshaded_rear);
    }

    #[test]
    fn opposite_surface_resolves_geometric_shading_at_the_rear_orientation() {
        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let shading = PvShadingConfig::Obstruction {
            azimuth_deg: 180.0,
            elevation_deg: 30.0,
            width_deg: 60.0,
            sky_view_factor: None,
            ground_view_factor: Some(0.25),
        };
        let front_factors = shading
            .resolve(30.0, 180.0)
            .unwrap()
            .factors(10.0, 180.0, 6);
        let rear_factors = shading.resolve(150.0, 0.0).unwrap().factors(10.0, 180.0, 6);
        assert_ne!(front_factors.diffuse, rear_factors.diffuse);
        let mut cfg = opposite_surface_config(0.8);
        cfg.shading = Some(shading);
        let mut front = sunny_front(front_sid);
        front.direct_w_m2 = 0.0;
        let mut rear = rear_surface(rear_sid);
        rear.direct_w_m2 = 0.0;
        let (mut pv, mut env) = initialized_pv(cfg, vec![front, rear]);
        env.weather.solar_altitude_deg = 10.0;
        env.weather.solar_azimuth_deg = 180.0;

        step_once(&mut pv, &env);

        approx_eq(
            pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(),
            80.0 * rear_factors.diffuse + 40.0 * rear_factors.reflected,
        );
    }

    #[test]
    fn ground_view_factor_bifacial_harvests_the_rear_without_a_rear_surface() {
        let mut cfg = base_pv_typed_config();
        cfg.bifacial = Some(PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: 1.0,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        });
        let sid = front_surface_id(&cfg);
        let (mut pv, mut env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        env.weather.ghi_w_m2 = 900.0;
        env.weather.dni_w_m2 = 800.0;
        env.weather.dhi_w_m2 = 100.0;
        env.weather.ground_albedo = 0.2;
        step_once(&mut pv, &env);

        let rear = pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
        assert!(
            rear > 0.0,
            "the ground-view rear harvest produces a rear POA"
        );
        assert_eq!(
            pv.pv_orientations().len(),
            1,
            "GroundViewFactor registers no extra Perez surface"
        );
        let g_front = sunny_front(sid).direct_w_m2
            + sunny_front(sid).diffuse_w_m2
            + sunny_front(sid).reflected_w_m2;
        approx_eq(
            pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
            g_front + 0.75 * rear,
        );
    }

    #[test]
    fn bifacial_soiling_attenuates_only_the_front_in_both_modes() {
        let models = [
            PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.8,
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: 0.8,
                ground_clearance_m: 1.0,
                module_length_m: 1.7,
                ground_albedo: None,
                rear_obstruction_factor: 1.0,
            },
        ];
        for bifacial in models {
            let mut clean_cfg = base_pv_typed_config();
            clean_cfg.system_losses_fraction = Some(0.0);
            clean_cfg.bifacial = Some(bifacial);
            let mut soiled_cfg = clean_cfg.clone();
            soiled_cfg.soiling = Some(super::soiling::SoilingConfig {
                rain_accum_period_s: 900.0,
                cleaning_threshold_m: 1.0,
                soiling_loss_rate_per_s: 0.0,
                grace_period_s: 0.0,
                max_soiling: 0.5,
                initial_soiling: 0.5,
            });
            let front_sid = front_surface_id(&clean_cfg);
            let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
            let surfaces = vec![sunny_front(front_sid), rear_surface(rear_sid)];
            let run = |cfg| {
                let (mut pv, mut env) = initialized_pv(cfg, surfaces.clone());
                env.weather.ghi_w_m2 = 900.0;
                env.weather.dni_w_m2 = 800.0;
                env.weather.dhi_w_m2 = 100.0;
                env.weather.ground_albedo = 0.2;
                step_once(&mut pv, &env);
                (
                    pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
                    pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(),
                )
            };

            let (clean_elec, clean_rear) = run(clean_cfg);
            let (soiled_elec, soiled_rear) = run(soiled_cfg);

            assert!(clean_rear > 0.0);
            approx_eq(clean_elec, 950.0 + 0.8 * clean_rear);
            approx_eq(soiled_rear, clean_rear);
            approx_eq(soiled_elec, 0.5 * 950.0 + 0.8 * clean_rear);
        }
    }

    #[test]
    fn a_part_load_inverter_is_dark_below_the_self_consumption_onset() {
        for model in [sandia_model(), tabulated_model()] {
            let cfg = part_load_config(model, None);
            let sid = front_surface_id(&cfg);
            let (mut pv, env) = initialized_pv(cfg, vec![dim_front(sid)]);
            let ports = step_once(&mut pv, &env);
            assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
            assert_eq!(pv.telemetry().get(tk::INVERTER_EFFICIENCY), Some(0.0));
            assert_eq!(ports.electrical.generation_power_w, 0.0);
        }
    }

    #[test]
    fn a_dark_part_load_inverter_suppresses_commanded_reactive_power() {
        for model in [sandia_model(), tabulated_model()] {
            let cfg = part_load_config(model, None);
            let sid = front_surface_id(&cfg);
            let (mut pv, env) = initialized_pv(cfg, vec![dim_front(sid)]);
            pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
                .expect("the reactive command is accepted");

            let ports = step_once(&mut pv, &env);

            assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
            assert_eq!(pv.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
            assert_eq!(ports.electrical.reactive_power_var, 0.0);
            assert_eq!(pv.core_output().flows.reactive_power_var, Some(0.0));
        }
    }

    #[test]
    fn part_load_inverters_convert_the_aggregate_dc_once() {
        for model in [sandia_model(), tabulated_model()] {
            let spec = PvArraySpec {
                capacity_w: 2000.0,
                tilt_deg: Some(30.0),
                azimuth_deg: Some(180.0),
                module_type: None,
                noct_c: None,
                array_type: None,
                sam_lut_path: None,
                attached_boundary_id: None,
                shading: None,
                iam: None,
                bifacial: None,
            };
            let mut cfg = part_load_config(model, None);
            cfg.capacity_w = 4000.0;
            cfg.arrays = Some(vec![spec.clone(), spec]);
            let sid = front_surface_id(&cfg);
            let mut front = dim_front(sid);
            front.direct_w_m2 = 40.0;
            let (mut pv, env) = initialized_pv(cfg, vec![front]);

            step_once(&mut pv, &env);

            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
            let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            assert!(
                dc / 2.0 < 100.0 && dc > 100.0 && ac > 0.0,
                "each array is below the onset but their aggregate is online: dc={dc}, ac={ac}"
            );
            let expected = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc).0;
            approx_eq(ac, expected);
        }
    }

    #[test]
    fn a_part_load_inverter_publishes_the_realised_efficiency_and_conserves_energy() {
        for model in [sandia_model(), tabulated_model()] {
            let cfg = part_load_config(model, None);
            let sid = front_surface_id(&cfg);
            let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
            step_once(&mut pv, &env);

            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
            let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
            let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
            approx_eq(
                pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
                ac / dc,
            );
            assert_eq!(curt, 0.0);
            let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
            approx_eq(capped + hw_clip, ac + clip + curt);
        }
    }

    #[test]
    fn an_export_cap_books_the_reduction_as_curtailment() {
        for model in [sandia_model(), tabulated_model()] {
            let cfg = part_load_config(model, Some(1000.0));
            let sid = front_surface_id(&cfg);
            let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
            step_once(&mut pv, &env);

            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
            let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
            let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
            let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
            let pre_clip = capped + hw_clip;
            assert!(pre_clip > 1000.0, "the cap binds: pre-clip {pre_clip}");
            approx_eq(ac, 1000.0);
            approx_eq(pre_clip, ac + clip + curt);
            approx_eq(curt, pre_clip - 1000.0);
        }
    }

    #[test]
    fn part_load_curtailment_fraction_precedes_the_export_cap() {
        let cfg = part_load_config(sandia_model(), Some(2000.0));
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![very_sunny_front(sid)]);
        pv.apply_control(&ControlSignal::CurtailmentPercent { percent: 50.0 })
            .expect("the curtailment command is accepted");
        step_once(&mut pv, &env);

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let (hardware_ac, hardware_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
        let after_fraction = 0.5 * hardware_ac;
        assert!(hardware_clip > 0.0 && after_fraction > 2000.0);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 2000.0);
        approx_eq(
            pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(),
            hardware_clip,
        );
        approx_eq(
            pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(),
            after_fraction - 2000.0,
        );
    }

    #[test]
    fn an_export_cap_without_a_part_load_model_preserves_scalar_hardware_clipping() {
        let mut baseline_cfg = base_pv_typed_config();
        baseline_cfg.inverter_capacity_w = Some(3000.0);
        let sid = front_surface_id(&baseline_cfg);
        let sunny = very_sunny_front(sid);
        let (mut baseline, env) = initialized_pv(baseline_cfg.clone(), vec![sunny.clone()]);
        step_once(&mut baseline, &env);
        let baseline_ac = baseline.telemetry().get(tk::AC_POWER_KW).unwrap();
        let baseline_clip = baseline.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let raw_ac = baseline_ac + baseline_clip;
        assert_eq!(baseline_ac, 3000.0);
        assert!(baseline_clip > 0.0);

        let mut capped_cfg = baseline_cfg;
        capped_cfg.export_limit_w = Some(1000.0);
        let (mut capped, env) = initialized_pv(capped_cfg, vec![sunny]);
        step_once(&mut capped, &env);
        let ac = capped.telemetry().get(tk::AC_POWER_KW).unwrap();
        let clip = capped.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let curt = capped.telemetry().get(tk::CURTAILMENT_KW).unwrap();

        approx_eq(ac, 1000.0);
        approx_eq(clip, baseline_clip);
        approx_eq(raw_ac, ac + clip + curt);
        approx_eq(
            capped.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
            DEFAULT_INVERTER_EFFICIENCY,
        );
    }

    #[test]
    fn a_zero_export_cap_with_der1547_uses_the_hardware_rating() {
        let mut cfg = part_load_config(sandia_model(), Some(0.0));
        cfg.der_1547 = Some(cat2_settings());
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        // Initializing succeeds: the IEEE 1547 per-unit base is the hardware
        // inverter rating (5000 W), not the zero export cap.
        step_once(&mut pv, &env);
        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
        let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
        approx_eq(ac, 0.0);
        approx_eq(capped + hw_clip, ac + clip + curt);
        approx_eq(pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(), 0.0);
    }

    #[test]
    fn a_part_load_inverter_reports_no_clipping_during_a_grid_outage() {
        let cfg = part_load_config(sandia_model(), None);
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);
        step_once(&mut pv, &nominal);
        assert!(
            pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap() > 0.0,
            "the sunny nominal step clips at the AC rating"
        );

        let mut outage = env_with_surfaces(vec![sunny], 25.0);
        outage.grid.voltage_pu = 0.0;
        step_once(&mut pv, &outage);
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::DC_POWER_KW), Some(0.0));
        assert_eq!(
            pv.telemetry().get(tk::INVERTER_CLIPPING_KW),
            Some(0.0),
            "a dead bus books no hardware clipping"
        );
    }

    #[test]
    fn an_export_cap_without_an_explicit_rating_uses_the_hardware_rating_for_der1547() {
        let mut cfg = base_pv_typed_config();
        cfg.export_limit_w = Some(4000.0);
        cfg.der_1547 = Some(cat2_settings());
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);
        step_once(&mut pv, &nominal);
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(4000.0));

        let mut high_frequency = env_with_surfaces(vec![sunny], 25.0);
        high_frequency.grid.frequency_hz = 60.536;
        step_once(&mut pv, &high_frequency);

        // The default hardware rating is the 5000 W DC nameplate, not the
        // legacy 4800 W nameplate-times-scalar-efficiency DER base. Category
        // II's 0.036 Hz deadband and 0.05 slope give a 1/6 pu reduction.
        let expected_ac = (0.8 - 1.0 / 6.0) * 5000.0;
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), expected_ac);
    }

    #[test]
    fn a_part_load_inverter_back_calculates_dc_on_a_der1547_droop() {
        for inverter_model in [sandia_model(), tabulated_model()] {
            let mut cfg = part_load_config(inverter_model, None);
            cfg.der_1547 = Some(cat2_settings());
            let sid = front_surface_id(&cfg);
            let sunny = sunny_front(sid);
            let (mut pv, env_nominal) = initialized_pv(cfg, vec![sunny.clone()]);
            step_once(&mut pv, &env_nominal);
            let baseline_ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();

            let mut hi_f = env_with_surfaces(vec![sunny], 25.0);
            hi_f.grid.frequency_hz = 60.536;
            step_once(&mut pv, &hi_f);
            let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
            let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
            assert!(
                ac < baseline_ac,
                "the droop sheds power: {ac} vs {baseline_ac}"
            );
            // The DC was recovered through the model's exact inverse, so
            // re-converting it returns the AC reference.
            let model = pv.inverter_model.as_ref().unwrap();
            approx_eq(model.ac_from_dc(dc).0, ac);
            approx_eq(
                pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
                ac / dc,
            );
        }
    }

    #[test]
    fn reinitializing_toggles_the_conditional_channels_cleanly() {
        assert_eq!(
            PV::checkpoint_version(),
            6,
            "the checkpoint version is unchanged"
        );

        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let surfaces = vec![sunny_front(front_sid), rear_surface(rear_sid)];

        let mut active = base_pv_typed_config();
        active.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        active.bifacial = Some(PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 1.0,
        });
        let active_ec =
            EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), active).unwrap();
        let inactive_ec = EquipmentConfig::from_typed(
            "PV South".to_string(),
            "PV".to_string(),
            base_pv_typed_config(),
        )
        .unwrap();
        let env = env_with_surfaces(surfaces, 25.0);

        let mut pv = PV::new(active_ec.clone());
        pv.init(&active_ec, &env).unwrap();
        assert!(pv.telemetry().contains_key(tk::IAM_FACTOR));
        assert!(pv.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2));
        assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 1);
        assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 1);

        pv.init(&inactive_ec, &env).unwrap();
        assert!(!pv.telemetry().contains_key(tk::IAM_FACTOR));
        assert!(!pv.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2));
        assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 0);
        assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 0);
        let inactive_json = serde_json::to_string(pv.telemetry()).unwrap();
        assert!(
            !inactive_json.contains(tk::IAM_FACTOR),
            "an unregistered channel leaves no JSON tombstone: {inactive_json}"
        );

        pv.init(&active_ec, &env).unwrap();
        assert!(pv.telemetry().contains_key(tk::IAM_FACTOR));
        assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 1);
        assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 1);
        let active_json = serde_json::to_string(pv.telemetry()).unwrap();
        let decoded: hares_types::Telemetry = serde_json::from_str(&active_json).unwrap();
        assert!(decoded.contains_key(tk::IAM_FACTOR));
        assert!(decoded.contains_key(tk::REAR_IRRADIANCE_W_M2));
    }

    #[test]
    fn opposite_surface_init_requires_the_rear_irradiance_surface() {
        let cfg = opposite_surface_config(0.8);
        let front_sid = front_surface_id(&cfg);
        let config =
            EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
        let env = env_with_surfaces(vec![sunny_front(front_sid)], 25.0);
        let mut pv = PV::new(config.clone());

        let err = pv
            .init(&config, &env)
            .expect_err("an opposite-surface array needs its rear irradiance");
        assert!(
            err.to_string().contains("rear SurfaceIrradiance"),
            "the error names the missing rear surface: {err}"
        );
    }

    #[test]
    fn init_fails_closed_for_optics_paired_with_a_sam_lut_or_insulated_back() {
        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let env = env_with_surfaces(vec![sunny_front(front_sid)], 25.0);

        let cases: Vec<(&str, PvConfig)> = vec![
            ("iam", {
                let mut cfg = base_pv_typed_config();
                cfg.sam_lut_path = Some("lut.csv".to_string());
                cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
                cfg
            }),
            ("bifacial", {
                let mut cfg = base_pv_typed_config();
                cfg.sam_lut_path = Some("lut.csv".to_string());
                cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
                    bifaciality_factor: 0.8,
                    rear_obstruction_factor: 1.0,
                });
                cfg
            }),
            ("inverter_model", {
                let mut cfg = base_pv_typed_config();
                cfg.sam_lut_path = Some("lut.csv".to_string());
                cfg.inverter_efficiency = None;
                cfg.inverter_capacity_w = Some(5000.0);
                cfg.inverter_model = Some(sandia_model());
                cfg
            }),
            ("InsulatedBack", {
                let mut cfg = base_pv_typed_config();
                cfg.array_type = Some("InsulatedBack".to_string());
                cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
                    bifaciality_factor: 0.8,
                    rear_obstruction_factor: 1.0,
                });
                cfg
            }),
        ];

        for (needle, cfg) in cases {
            let config =
                EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
            let mut pv = PV::new(config.clone());
            let err = pv
                .init(&config, &env)
                .expect_err("the conflicting configuration must fail closed at init");
            assert!(
                err.to_string().contains(needle),
                "the error must name {needle}: {err}"
            );
        }
    }

    #[test]
    fn stepping_with_active_optics_and_inverter_allocates_nothing() {
        let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let mut cfg = base_pv_typed_config();
        cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 0.9,
        });
        cfg.inverter_efficiency = None;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.inverter_model = Some(sandia_model());
        cfg.export_limit_w = Some(3000.0);
        let (mut pv, env) =
            initialized_pv(cfg, vec![sunny_front(front_sid), rear_surface(rear_sid)]);
        let mut ports = PortSlots::default();
        // Warm-in: the first step fills any lazily sized structure.
        pv.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        for _ in 0..4 {
            ports.zero();
            pv.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        assert_eq!(after, before, "the active PV step must not allocate");
    }
}
