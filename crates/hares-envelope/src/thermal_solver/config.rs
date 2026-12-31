use std::collections::{HashMap, HashSet};

use crate::NodeId;
use crate::boundary_rc::GroundDriver;
use crate::state_space::VentilationFlowModel;
use hares_physics::duct_model::MechanicalVentilationDirection;
use hares_physics::infiltration::TerrainClass;
use hares_physics::kiva_2d::{DailyWeather, GroundDomain2DConfig, HarmonicWeather};
use hares_physics::natural_ventilation::{DEFAULT_DISCHARGE_COEFFICIENT, OpeningSpec};
use hares_physics::solar::{GlazingCurve, OverhangGeometry};
use hares_types::{HaresError, ScheduleSource, ZoneId};
use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundaryCategory {
    Wall,
    Floor,
    Roof,
    Window,
    InternalMass,
    /// A two-sided partition between two distinct modelled indoor zones.
    /// Neither face is sky-exposed; each face exchanges heat with its own
    /// zone and the partition's conductive and radiative paths span both.
    InterzonePartition,
}

/// Per-boundary info needed for conduction heat flow diagnostics.
///
/// Computes convective heat transfer from the interior surface to zone air
/// using the TARP natural convection model evaluated per timestep:
///   `T_surface = radiation_frac × T_node + (1 - radiation_frac) × T_zone`
///   `h_conv = tarp_h_natural(tilt_deg, |T_surface - T_zone|, above_hotter)`
///   `Q_conv = h_conv × area_m2 × (T_surface - T_zone)`
///
/// The TARP model (Walton 1983) is the EnergyPlus default for interior
/// convection and scales with the cube root of surface-to-air ΔT.
/// Per-step recomputation fixes the frozen-film-coefficient defect for
/// diagnostics (interior film coefficients must recompute per timestep).
///
/// The A-matrix keeps the frozen init-time film as its linearization
/// baseline. A mapped StarMesh surface's diagnostic reads the same corrected
/// Schur reconstruction and live coefficient as the state projection; other
/// RC-node diagnostics evaluate the live coefficient without changing the
/// state-space discretization.
///
/// This matches OCHRE's `H_{surface}_{zone}` energy flow variable.
#[derive(Debug, Clone)]
pub enum BoundaryDiagnosticInfo {
    /// Boundary with RC interior node -- uses surface temperature from state vector.
    /// `T_surface = radiation_frac × T_node + (1 - radiation_frac) × T_zone`
    /// `Q = h_tarp(ΔT) × area × (T_surface - T_zone)`  [per-step TARP, not frozen R_film]
    RCNode {
        inner_state_index: usize,
        /// Zone whose air temperature drives the interior convection of this
        /// face. Each face of an inter-zone partition names its own zone.
        zone_id: ZoneId,
        area_m2: f64,
        /// Surface tilt from horizontal [°]; 0° = horizontal roof, 90° = vertical wall.
        /// Used to select the correct TARP natural convection formula branch.
        /// Ref: Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655.
        tilt_deg: f64,
        radiation_frac: f64,
        category: BoundaryCategory,
    },
    /// Boundary without RC node (window, fallback-R, or massless ground
    /// surface) -- uses steady-state UA against its own zone's air.
    /// `Q = UA * (T_driving - T_zone)` where T_driving is outdoor, ground,
    /// or the adjacent zone's air.
    /// Outdoor windows also add their per-step live exterior-film conductance
    /// residual, so their reported flux follows the solved live U-factor.
    SteadyState {
        /// Zone whose air temperature drives the boundary's interior side.
        zone_id: ZoneId,
        ua_w_k: f64,
        driving_temp: DrivingTemp,
        category: BoundaryCategory,
        /// Exterior surface identity for live-residual attribution, so the
        /// residual lands only on the boundary that owns it. Inter-zone
        /// diagnostics use `None`; `None` also remains valid for
        /// diagnostic-only window configurations without a live exterior
        /// surface.
        surface_id: Option<u32>,
    },
}

/// Which environmental temperature drives conduction for a non-RC boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrivingTemp {
    Outdoor,
    /// Air temperature of the zone on the boundary's exterior side.
    Zone(ZoneId),
    /// Ground driving temperature supplied by a [`GroundDriver`]: either the
    /// legacy Kusuda-Achenbach depth temperature or a 2D Kiva domain face
    /// interface temperature.
    Ground(GroundDriver),
}

/// How a solver-owned 2D Kiva ground domain is initialized at construction.
#[derive(Debug, Clone)]
pub enum GroundDomainInitialization {
    /// Annual daily weather history for the annual-mean deep-ground
    /// steady-state baseline followed by four 30-day implicit lead-in steps
    /// covering `start_day_of_year - 120` through `start_day_of_year`. Each
    /// lead-in step uses block-averaged daily weather and a seasonally
    /// estimated indoor temperature. A non-annual history
    /// falls back to the explicitly approximate harmonic profile with a
    /// warning.
    WeatherHistory {
        days: Vec<DailyWeather>,
        start_day_of_year: f64,
    },
    /// Explicitly approximate analytic harmonic soil profile for non-annual
    /// weather.
    ApproximateHarmonic(HarmonicWeather),
}

/// Configuration for one solver-owned 2D Kiva ground domain.
#[derive(Debug, Clone)]
pub struct KivaGroundDomainConfig {
    /// Validated domain geometry and soil/grade properties.
    pub domain: GroundDomain2DConfig,
    /// Initialization sequence run once at solver construction.
    pub initialization: GroundDomainInitialization,
    /// Indoor-air-to-floor-face resistance during weather-history
    /// initialization [m^2*K/W].
    pub floor_surface_resistance_m2_k_w: f64,
    /// Indoor-air-to-wall-face resistance during weather-history
    /// initialization [m^2*K/W].
    pub wall_surface_resistance_m2_k_w: f64,
    /// Meteorological-to-grade wind factor applied to the environment wind
    /// speed before the soil grade convection model (1.0 for wind already at
    /// the 0.03 m grade centroid).
    pub local_wind_factor: f64,
}

/// Reconstruction of a floating StarMesh surface temperature and its source
/// terms. External and source entries are `(input_column, weight)` pairs;
/// state entries are `(state_row, weight)` pairs.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundInterfaceReconstruction {
    /// Schur-complement weights reconstructing the surface temperature from
    /// the reduced HARES state rows.
    pub temp_from_state: Vec<(usize, f64)>,
    /// Schur-complement weights reconstructing the surface temperature from
    /// environmental input columns, including the ground driver itself.
    pub temp_from_ext: Vec<(usize, f64)>,
    /// Cross-surface Thevenin source input columns and weights.
    pub cross_sources: Vec<(usize, f64)>,
}

/// Coupling between one HARES exterior-face path and a 2D Kiva soil face.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundInterface {
    /// Kiva interface driver this path belongs to.
    pub driver: GroundDriver,
    /// State-vector row of the HARES outer face (outer material node for an
    /// RC path, or the zone air node for a direct-zone path).
    pub state_index: usize,
    /// Conductance from that state to the soil interface [W/K].
    pub conductance_w_k: f64,
    /// Exact floating-surface reconstruction for a massless StarMesh path.
    /// `None` for an outer-node RC path or a direct-zone ScriptF path.
    pub reconstruction: Option<GroundInterfaceReconstruction>,
}

/// Per-surface data for the conservative backward-Euler interior TARP
/// convection projection.
///
/// Every conditioned interior RC surface in StarMesh mode carries an exact
/// Schur map of its floating surface node. The projection reconstructs the
/// true surface temperature from that map and applies the EnergyPlus
/// `CalcASHRAEDetailedIntConvCoeff` TARP coefficient as an equal-and-opposite
/// surface-to-air input transfer, so the strict First-Law identity holds and
/// both the `h_live > h_static` and `h_live < h_static` regimes are corrected.
#[derive(Debug, Clone)]
pub struct InteriorConvectionSurface {
    /// Input column carrying the surface-node source (solar, radiant, and
    /// short-wave gain absorbed by the surface).
    pub surface_input_col: usize,
    /// State-vector row of the zone air node the surface exchanges with.
    pub zone_state_row: usize,
    /// Input column of the zone's sensible heat injection.
    pub zone_input_col: usize,
    /// Index of this surface's RC-node boundary diagnostic, when one is
    /// configured. The inside-face heat-gain column uses the same corrected
    /// Schur surface reconstruction as the projection instead of the legacy
    /// two-path surface divider.
    pub diagnostic_index: Option<usize>,
    /// Surface area (`m^2`).
    pub area_m2: f64,
    /// Outward-normal surface tilt from horizontal \[degrees\]: 0 roof,
    /// 90 wall, 180 floor in the HPXML convention. Selects the TARP branch.
    pub tilt_deg: f64,
    /// Frozen static interior film coefficient (`W/(m^2*K)`) the A-matrix
    /// carries; the projection applies the difference from the live TARP
    /// coefficient.
    pub h_static_w_m2_k: f64,
    /// Self Thevenin resistance of the surface node (`K/W`), `G_FF^-1[s, s]`.
    pub r_th_k_w: f64,
    /// `(state_row, M_FI[s, i])` pairs reconstructing the surface temperature
    /// from the reduced states.
    pub temp_from_state: Vec<(usize, f64)>,
    /// `(external_col, M_FE[s, e])` pairs reconstructing the surface
    /// temperature from the fixed external driving temperatures.
    pub temp_from_ext: Vec<(usize, f64)>,
    /// `(sibling_surface_input_col, G_FF^-1[s, s'])` cross terms to the other
    /// mapped surface nodes sharing the radiation star.
    pub cross_surface_inputs: Vec<(usize, f64)>,
}

/// Per-surface metadata for exact-T^4 interior longwave radiation in StarMesh
/// mode.
///
/// The surface temperature is reconstructed from the reduced state through
/// the floating-node Schur map captured at construction; the exact
/// area-weighted T^4 enclosure flux replaces the baked 293.15 K linearisation
/// for this surface.
#[derive(Debug, Clone)]
pub struct InteriorRadiationSurface {
    /// Input column carrying the surface-node source (solar, radiant, and
    /// short-wave gain absorbed by the surface, or the window glass node).
    pub input_col: usize,
    /// Surface area (`m^2`).
    pub area_m2: f64,
    /// Interior longwave emissivity [-].
    pub emissivity: f64,
    /// Self Thevenin resistance of the surface node (`K/W`), `G_FF^-1[s, s]`.
    pub r_th_k_w: f64,
    /// `(state_row, M_FI[s, i])` pairs reconstructing the surface temperature
    /// from the reduced states.
    pub temp_from_state: Vec<(usize, f64)>,
    /// `(external_col, M_FE[s, e])` pairs reconstructing the surface
    /// temperature from the fixed external driving temperatures.
    pub temp_from_ext: Vec<(usize, f64)>,
    /// `(sibling_surface_input_col, G_FF^-1[s, s'])` cross terms to the other
    /// mapped surface nodes sharing the radiation enclosure.
    pub cross_surface_inputs: Vec<(usize, f64)>,
}

/// Contiguous range of one zone's StarMesh radiation enclosure in
/// [`InteriorExchangeConfig::radiation_surfaces`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteriorRadiationEnclosure {
    /// First surface index in the flat surface list.
    pub surface_start: usize,
    /// Number of surfaces in the enclosure.
    pub surface_len: usize,
}

/// Dynamic ISO 15099 interior-convection metadata for one conditioned
/// exterior window glass node.
#[derive(Debug, Clone)]
pub struct WindowInteriorConvectionSurface {
    /// Zone whose air temperature and humidity drive the interior film.
    pub zone_id: ZoneId,
    /// State-vector row of that zone's air node.
    pub zone_state_row: usize,
    /// Input column of that zone's sensible heat injection.
    pub zone_input_col: usize,
    /// Input column of the conditioned exterior window's glass node.
    pub surface_input_col: usize,
    /// Index of the window's entry in
    /// [`InteriorExchangeConfig::radiation_surfaces`].
    pub radiation_surface_index: usize,
    /// Index of this window's steady-state boundary diagnostic, when configured.
    pub diagnostic_index: Option<usize>,
    /// Window area (`m^2`).
    pub area_m2: f64,
    /// Interior-face tilt from horizontal \[degrees\], HPXML convention.
    pub tilt_deg: f64,
    /// Window height (`m`) driving the ISO 15099 Rayleigh number.
    pub height_m: f64,
    /// Static interior convection coefficient the A-matrix bakes into the
    /// window's glass-node-to-air film (`W/(m^2*K)`).
    pub h_static_w_m2_k: f64,
}

/// Nonlinear interior surface-exchange metadata shared by the exact-T^4
/// longwave and dynamic ISO 15099 window-convection projections.
///
/// Empty (the default) disables both mechanisms, leaving the baked StarMesh
/// linearisation and static window film as constructed.
#[derive(Debug, Clone, Default)]
pub struct InteriorExchangeConfig {
    /// Flat radiating surfaces; each enclosure references a contiguous range.
    pub radiation_surfaces: Vec<InteriorRadiationSurface>,
    /// Per-zone StarMesh radiation enclosures partitioning `radiation_surfaces`.
    pub radiation_enclosures: Vec<InteriorRadiationEnclosure>,
    /// Conditioned exterior windows with dynamic interior convection.
    pub window_surfaces: Vec<WindowInteriorConvectionSurface>,
}

impl InteriorExchangeConfig {
    /// Whether either nonlinear interior-exchange mechanism has any surface
    /// to act on.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.radiation_surfaces.is_empty() || !self.window_surfaces.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InfiltrationMethod {
    AshraeWindStack {
        /// Combined stack coefficient `inf_c × inf_Cs` [m³/s / K^n_i].
        /// n_stories effect is baked into this via infiltration_height during setup.
        c_s: f64,
        /// Combined wind coefficient `inf_c × inf_Cw` [m³/s / (m/s)^(2·n_i)].
        c_w: f64,
        /// Shelter factor (`inf_sft` in OCHRE) [0, 1].
        shielding_coeff: f64,
        /// Pressure exponent in [0.5, 0.7]. 0.65 = typical residential (OCHRE default).
        n_i: f64,
    },
    Ela {
        ela_m2: f64,
        /// ELA stack coefficient [L/(s·cm⁴·K)].
        stack_coeff: f64,
        /// ELA wind coefficient [L/(s·cm⁴·(m/s)²)].
        wind_coeff: f64,
    },
    Ach {
        ach: f64,
    },
}

impl Default for InfiltrationMethod {
    /// Zero air-changes-per-hour — hermetically sealed building.
    ///
    /// This is a **conservative sentinel** used when a zone is absent from
    /// `ThermalSolverConfig::infiltration`.  Zero ACH eliminates all
    /// wind/stack-driven infiltration and the associated sensible and latent
    /// loads, which is safe for a "no data" baseline (it will not invent
    /// fictitious loads) but is physically unrealistic for any occupied
    /// building.  Production code should override this via the per-zone
    /// infiltration map.
    fn default() -> Self {
        Self::Ach { ach: 0.0 }
    }
}

/// How an unbalanced mechanical ventilation fan's flow combines with
/// infiltration and natural ventilation.
///
/// [`Self::Quadrature`] is the default and keeps the OCHRE Pythagorean
/// combination. [`Self::Additive`] adds the fan flow to the infiltration and
/// natural ventilation flow, the ASHRAE 140 Section 7.2.2.1.5 night-ventilation
/// rule. A balanced ERV/HRV system keeps its recovery form regardless of this
/// mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduledVentilationCombination {
    /// `sqrt((infiltration + natural)^2 + forced^2)`, the default.
    #[default]
    Quadrature,
    /// `(infiltration + natural) + forced`, with each component left unscaled.
    Additive,
}

/// Runtime parameters for the thermal solver's ventilation/infiltration calculation.
///
/// Distinct from the equipment-level `VentilationConfig` in `hares-equipment`, which owns
/// the full ERV/HRV specification. This struct holds only the parameters the infiltration
/// solver needs: flow distribution per zone, whether the system is balanced, recovery
/// efficiencies, and the mechanical direction the live duct step context carries.
///
/// # Default recovery efficiencies
///
/// `sensible_recovery_efficiency` and `latent_recovery_efficiency` both default to `0.0`
/// — i.e. no heat/moisture recovery from the exhaust stream. This is the correct default
/// for dwellings without an ERV/HRV (unbalanced or natural-ventilation-only systems).
/// When a balanced ERV/HRV is configured, both efficiencies must be set explicitly to
/// the manufacturer-rated values (typically 0.65–0.85 for modern units).
#[derive(Debug, Clone, Default)]
pub struct MechanicalVentilationParams {
    pub zone_flow_m3_s: HashMap<ZoneId, f64>,
    /// The schedule column whose per-step value is the forced ventilation
    /// flow for the indoor zone, in m³/s: the column's position in the
    /// schedule's own column list, read through
    /// [`hares_types::ScheduleSource::schedule_column_value`] (the wrap
    /// boundary, the finiteness guard) at every step. The schedule is the
    /// flow's most specific input: an hour-resolved fan rate replaces the
    /// constants on the indoor zone; the constants (`zone_flow_m3_s`, and
    /// the solver's `ventilation_flow_m3_s` for the indoor zone) remain the
    /// default when no column is declared. `None` (the default) is the
    /// constant-driven configuration.
    pub flow_schedule_col: Option<usize>,
    /// Per-zone scheduled mechanical ventilation columns: each entry maps a
    /// zone to the schedule column carrying its forced flow in m3/s. The
    /// legacy `flow_schedule_col` continues to govern the primary indoor
    /// zone bit-for-bit; this list extends scheduled coupling to additional
    /// zones of a multi-zone building through the same diagonal semi-implicit
    /// coupling.
    pub zone_flow_schedule_cols: Vec<(ZoneId, usize)>,
    /// Whether the ventilation system is balanced (ERV, HRV, or balanced fan).
    /// Recovery efficiencies are only applied for balanced systems.
    /// Unbalanced fans combine with infiltration by [`Self::scheduled_combination`].
    pub balanced: bool,
    /// How an unbalanced fan's flow combines with infiltration and natural
    /// ventilation. Defaults to [`ScheduledVentilationCombination::Quadrature`];
    /// [`ScheduledVentilationCombination::Additive`] is the scheduled
    /// night-ventilation option. Balanced ERV/HRV recovery ignores it.
    pub scheduled_combination: ScheduledVentilationCombination,
    /// Direction classification of the mechanical ventilation system,
    /// derived from configuration at assembly and updated by live roster
    /// replacement. The thermal snapshot carries it so restore resumes the
    /// written roster rather than the rebuilding solver's configuration.
    pub mechanical_direction: MechanicalVentilationDirection,
    /// Sensible heat recovery efficiency [0.0–1.0].
    /// Reduces the sensible ventilation load for balanced systems.
    pub sensible_recovery_efficiency: f64,
    /// Latent heat recovery efficiency [0.0–1.0].
    /// Reduces the latent ventilation load for balanced systems.
    pub latent_recovery_efficiency: f64,
    /// Discretized model variants for the scheduled flow's distinct values,
    /// built by the solver builder when the configuration declares a
    /// `flow_schedule_m3_s` column. Each variant bakes the recovery-independent
    /// `unrecovered_conductance_w_k` into its continuous matrices on the zone
    /// air node before discretization, so the step's within-step dynamics
    /// move the surface nodes against the fan-pinned zone air; the per-step
    /// full-column Woodbury coupling carries the recovery offset and every
    /// operating-density/infiltration/natural-ventilation residual. A live
    /// recovery or balance change updates the affected couplings in place
    /// without re-discretizing the variants. Empty (the default) on the
    /// constants' path, where the whole airflow conductance rides the
    /// per-step coupling.
    pub flow_models: Vec<VentilationFlowModel>,
}

impl MechanicalVentilationParams {
    /// The sensible effectiveness factor multiplying the scheduled airflow
    /// conductance: `1 - sensible_recovery_efficiency` for a balanced system
    /// with recovery, `1` for an unbalanced system. The scheduled-flow
    /// variants stay on the recovery-independent conductance; this factor
    /// scales the net airflow coupling that carries the recovery offset.
    #[must_use]
    pub fn forced_sensible_factor(&self) -> f64 {
        Self::forced_sensible_factor_for(self.balanced, self.sensible_recovery_efficiency)
    }

    /// [`Self::forced_sensible_factor`] for a candidate balance/recovery pair
    /// before it is installed on the configuration.
    #[must_use]
    pub fn forced_sensible_factor_for(balanced: bool, sensible_recovery_efficiency: f64) -> f64 {
        if balanced {
            1.0 - sensible_recovery_efficiency
        } else {
            1.0
        }
    }
}

/// The validated control policy for natural ventilation through operable
/// windows.
///
/// The mode-dependent variants carry only the fields that mode reads, so an
/// illegal combination (a comfort base on a scheduled policy, a schedule on
/// a disabled one) is unrepresentable in the solver hot loop. The assembly
/// boundary converts the input layer's DTO into this enum once, after
/// validation.
#[derive(Debug, Clone, PartialEq)]
pub enum NaturalVentilationPolicy {
    /// The OCHRE comfort gate: flow is suppressed unless the zone is warmer
    /// than both the outdoors and `t_base_c`, with optional outdoor humidity
    /// and temperature cutoffs and an optional stateless schedule that
    /// multiplies the opening fraction.
    AutomaticComfort {
        /// Comfort base temperature [°C]. Flow is suppressed at or below it.
        t_base_c: f64,
        /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
        /// suppressed; `None` disables the humidity gate.
        max_outdoor_humidity_ratio: Option<f64>,
        /// Outdoor temperature below which flow is suppressed.
        min_outdoor_temp_c: Option<f64>,
        /// Outdoor temperature above which flow is suppressed.
        max_outdoor_temp_c: Option<f64>,
        /// Stateless schedule multiplying the opening fraction.
        schedule: Option<ScheduleSource>,
    },
    /// A stateless schedule drives the opening fraction. The comfort gate,
    /// base temperature and adjustment factor are bypassed so reverse-stack
    /// and night-flush schedules work; the outdoor cutoffs still apply.
    Scheduled {
        /// Stateless schedule driving the opening fraction.
        schedule: ScheduleSource,
        /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
        /// suppressed; `None` disables the humidity gate.
        max_outdoor_humidity_ratio: Option<f64>,
        /// Outdoor temperature below which flow is suppressed.
        min_outdoor_temp_c: Option<f64>,
        /// Outdoor temperature above which flow is suppressed.
        max_outdoor_temp_c: Option<f64>,
    },
    /// A constant scheduled multiplier of one: the windows open to
    /// `open_fraction` whenever the step is available, bypassing the comfort
    /// gate. The outdoor cutoffs, `UnavailablePeriod`, `close_on_hvac` and
    /// `max_ach` still apply.
    ForcedOpen {
        /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
        /// suppressed; `None` disables the humidity gate.
        max_outdoor_humidity_ratio: Option<f64>,
        /// Outdoor temperature below which flow is suppressed.
        min_outdoor_temp_c: Option<f64>,
        /// Outdoor temperature above which flow is suppressed.
        max_outdoor_temp_c: Option<f64>,
    },
    /// Natural ventilation is disabled: the effective open fraction is
    /// always zero and the AFN solve never runs.
    NoVent,
}

impl NaturalVentilationPolicy {
    /// The stateless schedule this policy reads, or `None` for the constant
    /// and disabled modes.
    #[must_use]
    pub fn schedule(&self) -> Option<&ScheduleSource> {
        match self {
            Self::AutomaticComfort { schedule, .. } => schedule.as_ref(),
            Self::Scheduled { schedule, .. } => Some(schedule),
            Self::ForcedOpen { .. } | Self::NoVent => None,
        }
    }

    /// The comfort base temperature when the policy gates on it.
    #[must_use]
    pub fn t_base_c(&self) -> Option<f64> {
        match self {
            Self::AutomaticComfort { t_base_c, .. } => Some(*t_base_c),
            Self::Scheduled { .. } | Self::ForcedOpen { .. } | Self::NoVent => None,
        }
    }

    /// The outdoor humidity cutoff when the policy declares one.
    #[must_use]
    pub fn max_outdoor_humidity_ratio(&self) -> Option<f64> {
        match self {
            Self::AutomaticComfort {
                max_outdoor_humidity_ratio,
                ..
            }
            | Self::Scheduled {
                max_outdoor_humidity_ratio,
                ..
            }
            | Self::ForcedOpen {
                max_outdoor_humidity_ratio,
                ..
            } => *max_outdoor_humidity_ratio,
            Self::NoVent => None,
        }
    }

    /// The lower outdoor temperature cutoff when the policy declares one.
    #[must_use]
    pub fn min_outdoor_temp_c(&self) -> Option<f64> {
        match self {
            Self::AutomaticComfort {
                min_outdoor_temp_c, ..
            }
            | Self::Scheduled {
                min_outdoor_temp_c, ..
            }
            | Self::ForcedOpen {
                min_outdoor_temp_c, ..
            } => *min_outdoor_temp_c,
            Self::NoVent => None,
        }
    }

    /// The upper outdoor temperature cutoff when the policy declares one.
    #[must_use]
    pub fn max_outdoor_temp_c(&self) -> Option<f64> {
        match self {
            Self::AutomaticComfort {
                max_outdoor_temp_c, ..
            }
            | Self::Scheduled {
                max_outdoor_temp_c, ..
            }
            | Self::ForcedOpen {
                max_outdoor_temp_c, ..
            } => *max_outdoor_temp_c,
            Self::NoVent => None,
        }
    }
}

/// Per-step airflow control the dwelling pipeline supplies to the thermal
/// solver's prepare and integrate phases.
///
/// `close_windows_for_hvac` is the pipeline's predictive interlock decision:
/// true when a space-conditioning HVAC unit is calling or will deliver this
/// step and the dwelling's policy closes on HVAC. The solver also closes on
/// actual space-conditioning ports; the dwelling scopes the dehumidification
/// port to standalone dehumidifiers through this control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AirflowControl {
    /// True when the pipeline decided to close operable windows because an
    /// indoor space-conditioning unit is active or will deliver.
    pub close_windows_for_hvac: bool,
    /// Whether any indoor space-conditioning unit had a direct call or a
    /// positive ideal-capacity delivery this step. Purely diagnostic (it feeds
    /// the observe-gated natural-ventilation telemetry) and never part of the
    /// airflow cache key, so it cannot change the solve's physics or cost.
    pub hvac_delivery_call: bool,
    /// The dwelling's authoritative actual standalone-dehumidifier state at
    /// integration. `Some` scopes the aggregate dehumidification port to real
    /// dehumidifier equipment, excluding heat-pump water heaters that share
    /// the category. `None` retains the standalone solver's port-derived
    /// failsafe. Never part of the airflow cache key: it only resolves which
    /// equipment owns the already-present actual port.
    pub actual_dehumidifier_active: Option<bool>,
}

/// How a doorway's runtime opening fraction is produced for each step.
///
/// The manifest contract admits either an explicit constant fraction or a
/// stateless schedule column whose evaluated value is the fraction.
#[derive(Debug, Clone, PartialEq)]
pub enum DoorwayOpenFraction {
    /// Constant fraction in `[0, 1]`.
    Constant(f64),
    /// Stateless schedule source whose step value is the fraction in `[0, 1]`.
    Schedule(Box<ScheduleSource>),
}

impl DoorwayOpenFraction {
    /// Evaluates the opening fraction for one step, rejecting a schedule read
    /// failure or a value outside `[0, 1]` fail-closed.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the schedule source is stateful or its value is out
    /// of range, or when the constant fraction is outside `[0, 1]`.
    pub fn evaluate(
        &self,
        env: &hares_types::EnvironmentState,
    ) -> std::result::Result<f64, HaresError> {
        match self {
            Self::Constant(fraction) => {
                if fraction.is_finite() && (0.0..=1.0).contains(fraction) {
                    Ok(*fraction)
                } else {
                    Err(HaresError::Envelope(format!(
                        "doorway constant open fraction must be finite and in [0, 1], got \
                         {fraction}"
                    )))
                }
            }
            Self::Schedule(schedule) => schedule.value_at_stateless(env),
        }
    }

    /// Whether this opening-fraction source is constant or stateless.
    #[must_use]
    pub fn is_stateless(&self) -> bool {
        match self {
            Self::Constant(_) => true,
            Self::Schedule(schedule) => schedule.is_stateless(),
        }
    }
}

/// One doorway or open partition connecting two modelled thermal zones.
///
/// The connection carries the physical opening geometry and discharge
/// coefficient; its runtime flow and frozen sensible conductance are
/// evaluated from the step-start zone temperatures.
#[derive(Debug, Clone, PartialEq)]
pub struct DoorwayConfig {
    /// Stable connection identifier, echoed in [`hares_types::InterzoneExchange`].
    pub connection_id: String,
    /// Zone on the from side of the connection.
    pub zone_a: ZoneId,
    /// Zone on the to side of the connection.
    pub zone_b: ZoneId,
    /// Opening width `[m]`, finite and positive.
    pub width_m: f64,
    /// Opening height `[m]`, finite and positive.
    pub height_m: f64,
    /// Discharge coefficient in `(0, 1]`, default 0.60 for a sharp-edged door.
    pub discharge_coefficient: f64,
    /// Runtime opening fraction source.
    pub open_fraction: DoorwayOpenFraction,
    /// Opening fraction used during design-day autosizing, in `[0, 1]`.
    ///
    /// Resolved once at assembly from the doorway's explicit sizing
    /// override, a permanent opening's declared constant fraction, or the
    /// Manual J room-isolation default of `0.0` for a closeable interior
    /// door.
    pub sizing_open_fraction: f64,
}

impl DoorwayConfig {
    /// A doorway with the Brown and Solvason sharp-edged default discharge
    /// coefficient `0.60` and a constant opening fraction.
    ///
    /// The sizing fraction defaults to the constant runtime fraction, or
    /// `0.0` (Manual J room isolation) for a scheduled opening; production
    /// assembly sets the resolved sizing state explicitly.
    #[must_use]
    pub fn new(
        connection_id: impl Into<String>,
        zone_a: ZoneId,
        zone_b: ZoneId,
        width_m: f64,
        height_m: f64,
        open_fraction: DoorwayOpenFraction,
    ) -> Self {
        let sizing_open_fraction = match &open_fraction {
            DoorwayOpenFraction::Constant(fraction) => *fraction,
            DoorwayOpenFraction::Schedule(_) => 0.0,
        };
        Self {
            connection_id: connection_id.into(),
            zone_a,
            zone_b,
            width_m,
            height_m,
            discharge_coefficient: hares_physics::constants::DEFAULT_DOORWAY_DISCHARGE_COEFF,
            open_fraction,
            sizing_open_fraction,
        }
    }

    /// Sets the doorway's resolved design-day sizing open fraction.
    #[must_use]
    pub fn with_sizing_open_fraction(mut self, sizing_open_fraction: f64) -> Self {
        self.sizing_open_fraction = sizing_open_fraction;
        self
    }
}

/// Configuration for natural ventilation through operable windows.
///
/// Each entry in [`Self::openings`] is one facade/storey aperture fed to the
/// EnergyPlus AirflowNetwork solver in
/// [`hares_physics::natural_ventilation`]. The solver integrates the vertical
/// buoyancy and wind pressure across every aperture, solves the zone reference
/// pressure that balances their mass flows, and applies the control policy's
/// comfort gate, outdoor cutoffs, adjustment factor and air-change cap outside
/// the pressure solve.
///
/// # Defaults
/// The assembled default policy is [`NaturalVentilationPolicy::AutomaticComfort`]
/// with `t_base_c` 22.778 °C (73 °F), `max_outdoor_humidity_ratio`
/// 0.0115 kg/kg, `open_fraction` 0.20 and `max_ach` 20.0.
///
/// # References
/// - EnergyPlus `AirflowNetwork` `Solver.cpp` and `Elements.cpp`.
/// - OpenStudio-HPXML v1.12.0 `resources/airflow.rb` (natural ventilation).
/// - ASHRAE Handbook of Fundamentals, Chapter 24.
#[derive(Debug, Clone, PartialEq)]
pub struct NaturalVentilationConfig {
    /// The operable apertures, one per operable window and storey band.
    pub openings: Vec<OpeningSpec>,
    /// Terrain class driving the local wind profile.
    pub terrain: TerrainClass,
    /// Runtime fraction of each aperture's openable area that is open.
    pub open_fraction: f64,
    /// Air-change cap [1/h] applied outside the pressure solve.
    pub max_ach: f64,
    /// Whether an active indoor space-conditioning unit closes the windows.
    pub close_on_hvac: bool,
    /// The validated control policy this config evaluates each step.
    pub policy: NaturalVentilationPolicy,
}

impl NaturalVentilationConfig {
    /// OpenStudio-HPXML default comfort base temperature (73 °F in °C).
    pub const DEFAULT_T_BASE_C: f64 = 22.778;
    /// Building America HSP outdoor humidity threshold [kg/kg].
    pub const DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO: f64 = 0.0115;
    /// OpenStudio-HPXML runtime open fraction of the openable area.
    pub const DEFAULT_OPEN_FRACTION: f64 = 0.20;
    /// OCHRE air-change cap [1/h].
    pub const DEFAULT_MAX_ACH: f64 = 20.0;
    /// The sash share of an operable window's area
    /// (`open_window_area = area * fraction_operable * 0.5 * 0.2`).
    pub const OPENABLE_AREA_FRACTION: f64 = 0.5;
    /// The ANSI/RESNET/ICC 301 default window operable fraction.
    pub const DEFAULT_FRACTION_OPERABLE: f64 = 0.67;
    /// OpenStudio-HPXML default window aperture height (4.0 ft).
    pub const DEFAULT_WINDOW_HEIGHT_M: f64 = 1.2192;
    /// An 8 ft ceiling: the reference zone height for the convenience
    /// constructor.
    pub const DEFAULT_CEILING_HEIGHT_M: f64 = 2.4384;

    /// Construct a single South-facing 1-storey aperture from a total window
    /// area, applying the ANSI/RESNET/ICC 301 default operable fraction and the
    /// sash share so `openable_area_m2 = area * 0.67 * 0.5`.
    ///
    /// The convenience path for callers that have only a total window area
    /// rather than per-window geometry; real HPXML dwellings build their
    /// apertures from parsed window and wall geometry in `solver_builder`.
    pub fn from_window_area(total_window_area_m2: f64) -> Self {
        let height_m = Self::DEFAULT_WINDOW_HEIGHT_M;
        let ceiling_m = Self::DEFAULT_CEILING_HEIGHT_M;
        Self {
            openings: vec![OpeningSpec {
                azimuth_deg: 180.0,
                openable_area_m2: total_window_area_m2
                    * Self::DEFAULT_FRACTION_OPERABLE
                    * Self::OPENABLE_AREA_FRACTION,
                height_m,
                z_bot_m: (ceiling_m - height_m) / 2.0,
                side_ratio: 1.0,
                discharge_coefficient: DEFAULT_DISCHARGE_COEFFICIENT,
            }],
            terrain: TerrainClass::Suburban,
            open_fraction: Self::DEFAULT_OPEN_FRACTION,
            max_ach: Self::DEFAULT_MAX_ACH,
            close_on_hvac: true,
            policy: NaturalVentilationPolicy::AutomaticComfort {
                t_base_c: Self::DEFAULT_T_BASE_C,
                max_outdoor_humidity_ratio: Some(Self::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO),
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
                schedule: None,
            },
        }
    }
}

impl WindowSolarProperties {
    /// Construction-time validation of one window's solar optics.
    ///
    /// The solver derives two quantities from these fields without a runtime
    /// guard: the inward-flowing absorbed share `SHGC - τ` (already `N_i · α_sol`)
    /// and the true glass absorptance `(SHGC - τ) / radiation_frac`. Both must
    /// be physical, so this fails closed at construction rather than clamping
    /// mid-step.
    ///
    /// Rejects, naming the surface:
    /// - a non-finite or out-of-range `radiation_frac` (must be `0 < N_i <= 1`);
    /// - a season whose SHGC is below `transmittance - 1e-6`, or whose derived
    ///   glass absorptance is non-finite;
    /// - a season whose hemispherical back-absorption `τ_diffuse + α_sol`
    ///   exceeds 1 (a window cannot sink more than all incident diffuse).
    ///
    /// Normal-incidence `τ + α_sol` may legitimately exceed 1 (the EnergyPlus
    /// Step 4/5 polynomials reach 1.0214); only the diffuse-weighted sum is
    /// checked.
    pub fn validate(&self, surface_id: u32) -> std::result::Result<(), String> {
        let n_i = self.radiation_frac;
        // `!(finite && 0 < n_i <= 1)` keeps NaN and both signed zeros in the
        // rejection path.
        if !(n_i.is_finite() && n_i > 0.0 && n_i <= 1.0) {
            return Err(format!(
                "window {surface_id}: radiation_frac ({n_i}) must be finite and in \
                 (0, 1]; it is the inward-flowing fraction N_i that converts glass \
                 absorptance to the inward absorbed share"
            ));
        }
        for (season, shgc, transmittance) in [
            ("summer", self.shgc, self.transmittance),
            ("winter", self.winter_shgc, self.winter_transmittance),
        ] {
            // `partial_cmp` keeps the non-finite cases in the rejection path:
            // a NaN on either side never satisfies the comparison.
            let holds = shgc
                .partial_cmp(&(transmittance - 1e-6))
                .is_some_and(|ord| ord != std::cmp::Ordering::Less);
            if !holds {
                return Err(format!(
                    "window {surface_id}: {season} SHGC ({shgc}) is below the {season} \
                     transmittance ({transmittance}); the solar heat gain coefficient \
                     decomposes into the transmitted share plus an absorbed share, \
                     so it must be at least the transmittance"
                ));
            }
            let alpha = (shgc - transmittance) / n_i;
            let tau_diff = transmittance * self.glazing_curve.diffuse_iam();
            if !alpha.is_finite() || tau_diff + alpha > 1.0 + 1e-12 {
                return Err(format!(
                    "window {surface_id}: {season} glazing optics are unphysical: \
                     diffuse transmittance ({tau_diff}) plus glass absorptance ({alpha}) \
                     is non-finite or exceeds 1.0 (SHGC {shgc}, transmittance \
                     {transmittance}, radiation_frac {n_i})"
                ));
            }
        }
        Ok(())
    }
}

/// Solar properties for an individual window surface.
///
/// Used by the thermal solver to apply angle-of-incidence (IAM) corrections to
/// window solar gains, following the EnergyPlus angular transmittance model.
///
/// Pre-computed `transmittance` (`τ`) and `radiation_frac` (`N_i`) decompose
/// SHGC into transmitted and inward-flowing absorbed fractions per EnergyPlus
/// Steps 4-5: `SHGC = τ + N_i · α_sol`.
/// The `glazing_curve` is precomputed from `u_factor_w_m2_k` and `shgc` at
/// construction time to avoid recomputing it every timestep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSolarProperties {
    /// Summer effective SHGC at normal incidence (SHGC × summer shading coefficient).
    pub shgc: f64,
    /// Winter effective SHGC at normal incidence (SHGC × winter shading coefficient).
    pub winter_shgc: f64,
    /// Window U-factor [W/(m²·K)], used to select the EnergyPlus glazing curve.
    pub u_factor_w_m2_k: f64,
    /// Glazing area (m²).
    pub area_m2: f64,
    /// Summer solar transmittance at normal incidence (dimensionless).
    pub transmittance: f64,
    /// Winter solar transmittance at normal incidence (dimensionless).
    pub winter_transmittance: f64,
    /// Inward-flowing fraction `N_i` of the glass-absorbed solar [-]: of the
    /// total glass absorptance `α_sol`, this share reaches the zone and the
    /// rest conducts back out. `SHGC - τ = N_i · α_sol`, so
    /// `α_sol = (SHGC - τ) / radiation_frac`.
    pub radiation_frac: f64,
    /// Precomputed EnergyPlus glazing curve from `u_factor_w_m2_k` and `shgc`.
    pub glazing_curve: GlazingCurve,
    /// Surface tilt from horizontal [°]; 0° = horizontal, 90° = vertical.
    /// Used by autosizing to compute per-surface design-day solar irradiance.
    pub tilt_deg: f64,
    /// Surface azimuth [°] clockwise from north.
    /// Used by autosizing to compute per-surface design-day solar irradiance.
    pub azimuth_deg: f64,
    /// The effective geometric overhang shading this window, or `None` when it
    /// is unshaded. The autosizing loops shade their design-day POA with it and
    /// the resolved read-back reports it.
    pub overhang: Option<OverhangGeometry>,
}

/// One window's share of its zone's diffuse short-wave distribution
/// (EnergyPlus v24.2.0 `HeatBalanceSurfaceManager.cc:4272`: each window
/// joins the enclosure's `SUM1` with `Area × (TransDiff + AbsDiffBack)`).
///
/// Weights are `Area × coefficient`; the pool distributes over
/// `Σ opaque(A × α) + Σ windows(τ + α weights)`. The window's
/// transmittance-weighted share of the pool passes back out through the
/// glazing (lost); the absorptance-weighted share is absorbed in the glass
/// and splits by the window's inward-flowing fraction `n_i` (the rest
/// conducts out).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowDiffuseShare {
    /// `Area × effective diffuse transmittance` in m², the share of the
    /// zone's diffuse pool that leaves back out through this window.
    pub tau_weight: f64,
    /// `Area × back diffuse absorptance` in m², the share absorbed in the
    /// glass, split by `n_i`.
    pub alpha_weight: f64,
    /// Inward-flowing fraction of glass-absorbed solar [-] (the window
    /// model's N_i): `alpha_weight`'s share reaches zone air, the rest
    /// conducts out.
    pub n_i: f64,
}

impl WindowDiffuseShare {
    /// The window's total weight in the distribution denominator, in m².
    pub fn weight(&self) -> f64 {
        self.tau_weight + self.alpha_weight
    }
}

/// One interior surface participating in intra-zone longwave radiation exchange.
///
/// Each entry describes a surface node within a zone (e.g. ceiling, floor, wall).
/// The linearised longwave heat flux is accumulated into `input_index` of the
/// solver's input vector `u` each timestep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InteriorSurfaceInfo {
    /// Index into the state vector `x` for the RC node approximating this surface's
    /// temperature.  In a lumped-zone model use the zone air state index; the net
    /// exchange then collapses to zero because all surfaces share the same temperature.
    pub state_index: usize,
    /// Index into the input vector `u` where the net LW heat flux (W) is added.
    pub input_index: usize,
    /// Surface area (m²).
    pub area_m2: f64,
    /// Longwave emissivity [-].
    pub emissivity: f64,
    /// Fraction of the true surface temperature attributable to the RC node [-].
    ///
    /// Defined as `R_film / (R_film + R_material)` where `R_film` is the interior
    /// convective film resistance and `R_material` is the resistance from the film
    /// to the capacitor node.  The true interior surface temperature is then:
    ///
    ///   `T_surf = radiation_frac × T_node + (1 - radiation_frac) × T_zone`
    ///
    /// A value of `1.0` means the node temperature *is* the surface temperature
    /// (film R dominates: surface sits at the wall node, not at zone air).
    /// A value of `0.0` means the surface temp equals zone air temp
    /// (no film R: node is on the zone side).
    /// For lightweight boundaries with significant film resistance the correction
    /// can be several degrees.
    ///
    /// Range: `[0, 1]`.  Default: `1.0`.
    pub radiation_frac: f64,
    /// Interior radiative film resistance converted to K/W.
    ///
    /// Used by the iterative interior LWR solver to convert net radiative
    /// surface flux (W) into a surface-temperature perturbation:
    /// `T_surf,new = T_surf,base + Q_lwr * rad_res_k_w`.
    pub rad_res_k_w: f64,
    /// Solar absorptance [-] for interior solar distribution.
    ///
    /// Fraction of incident solar radiation absorbed by this surface.
    /// Per-surface value from HPXML `SolarAbsorptance`, or
    /// `INTERIOR_SOLAR_ABSORPTANCE_DEFAULT` (0.70, EnergyPlus Material IDD default).
    /// `0.0` means the surface is excluded from solar distribution.
    pub solar_absorptance: f64,
    /// Whether this surface is a floor (receives beam solar preferentially).
    ///
    /// Whether this surface is a floor. Beam solar is distributed by the
    /// cosine model (`beam_cosine_factor`): each face's weight is
    /// area × absorptance × max(0, cos-of-incidence) against the sun
    /// position — floors dominate near noon, the wall opposite the sun
    /// dominates at low altitude; `is_floor` is retained for reporting and
    /// legacy call paths only.
    pub is_floor: bool,
    /// Boundary tilt [°] (0 = ceiling, 90 = wall, 180 = floor) — used by the
    /// cosine beam-solar distribution.
    pub tilt_deg: f64,
    /// Boundary outward azimuth [°] clockwise from north (180 = south).
    pub azimuth_deg: f64,
    /// Optional driving temperature for surface temperature computation.
    ///
    /// For window surfaces without RC nodes, the interior surface temperature is
    /// driven by outdoor conduction through the glass:
    ///   `T_surf = radiation_frac × T_driving + (1 - radiation_frac) × T_zone`
    /// where `radiation_frac = R_film_int / R_total` is the window's interior
    /// film divided into its assembled boundary series (glass, interior film,
    /// and baseline exterior film), and `T_driving` comes from outdoor air,
    /// ground, or an adjacent zone's air.
    ///
    /// When `None`, `state_index` is used to read T_node from the state vector
    /// (standard RC-node behavior).
    pub driving_temp: Option<DrivingTemp>,
}

/// Per-zone interior solar distribution configuration.
///
/// Independent of `InteriorLwrZoneConfig` so that solar distribution works
/// in both `StarMesh` and `ScriptF` interior LWR modes. In `StarMesh` mode,
/// `interior_lwr_zones` is empty (radiation is in the A-matrix), but solar
/// still needs to be distributed to surface nodes via `radiation_frac`.
#[derive(Debug, Clone, Default)]
pub struct InteriorSolarZoneConfig {
    pub zone_id: ZoneId,
    pub surfaces: Vec<InteriorSolarSurfaceInfo>,
}

/// Surface info needed for interior solar distribution only.
///
/// A subset of `InteriorSurfaceInfo` — just the fields required to split
/// absorbed solar between the surface RC node and zone air.
#[derive(Debug, Clone)]
pub struct InteriorSolarSurfaceInfo {
    /// Index into input vector `u` for the surface RC node; the builder
    /// always sets it to the surface's own input. Windows are
    /// excluded from the radiant distribution by `solar_absorptance = 0.0`
    /// (set at construction in solver_builder.rs), not by a `None` index.
    pub input_index: Option<usize>,
    /// Surface area (m²).
    pub area_m2: f64,
    /// Solar absorptance [-].
    pub solar_absorptance: f64,
    /// Fraction of absorbed solar deposited to the RC node.
    /// Remainder `(1 - radiation_frac)` goes to zone air.
    pub radiation_frac: f64,
    /// Whether this surface is a floor (receives beam solar preferentially).
    pub is_floor: bool,
    /// Boundary tilt [°] (0 = horizontal facing up / ceiling, 90 = vertical
    /// wall, 180 = horizontal facing down / floor) — the HPXML convention
    /// shared with `ExteriorSurfaceInfo::tilt_deg`. Used by the cosine
    /// beam-solar distribution: the beam illuminates the interior face
    /// in proportion to `max(0, u_sun · n_in)` with `n_in` the into-room
    /// normal derived from tilt/azimuth.
    pub tilt_deg: f64,
    /// Boundary outward azimuth [°] clockwise from north (180 = south).
    /// See `tilt_deg` for the distribution role.
    pub azimuth_deg: f64,
}

/// Interior longwave radiation configuration for one zone.
///
/// Surfaces listed here participate in grey interchange (ScriptF) interior LW
/// exchange each timestep. The Gebhart factors are pre-computed at init from
/// approximate view factors and emissivities (EnergyPlus method).
#[derive(Debug, Clone, Default)]
pub struct InteriorLwrZoneConfig {
    /// Zone this configuration applies to.
    pub zone_id: ZoneId,
    /// Surfaces in this zone participating in interior LW exchange.
    pub surfaces: Vec<InteriorSurfaceInfo>,
    /// Pre-computed ScriptF grey interchange factors (computed at init).
    /// `None` until `compute_scriptf()` is called.
    pub scriptf: Option<crate::longwave_radiation::ScriptFCoefficients>,
}

impl InteriorLwrZoneConfig {
    /// Pre-compute interior LWR exchange factors from surface properties.
    ///
    /// Caches ε·σ·A factors and view factors for the exact T⁴ radiosity path.
    /// Call after populating `surfaces`. Enables the exact T⁴ solver path
    /// in `apply_interior_longwave_inputs()` (falls back to linearized if not called).
    pub fn compute_scriptf(&mut self) {
        if self.surfaces.len() >= 2 {
            let interior_surfaces: Vec<crate::longwave_radiation::InteriorSurface> = self
                .surfaces
                .iter()
                .map(|s| crate::longwave_radiation::InteriorSurface {
                    area_m2: s.area_m2,
                    emissivity: s.emissivity,
                })
                .collect();
            self.scriptf = Some(crate::longwave_radiation::ScriptFCoefficients::compute(
                &interior_surfaces,
            ));
        }
    }
}

/// Metadata for one exterior surface used to compute longwave radiation and
/// live exterior convection at runtime.
///
/// The solver prepares the tilt-only sky view factor, the window's
/// overhang-adjusted sky coefficient, and construction-derived convection
/// scalars from this resolved geometry at construction.
///
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExteriorSurfaceInfo {
    /// Unique surface identifier matching [`hares_types::environment::SurfaceIrradiance::surface_id`] in weather data.
    pub surface_id: u32,
    /// Index into the state vector `x` for the RC node whose temperature approximates this surface.
    pub state_index: usize,
    /// Index into the input vector `u` where exterior longwave and live-convection
    /// fluxes (W) are accumulated.
    pub input_index: usize,
    /// Surface area (m²).
    pub area_m2: f64,
    /// Longwave emissivity [-]; use [`crate::EMISSIVITY_DEFAULT`] (0.90) for opaque surfaces.
    pub emissivity: f64,
    /// Surface tilt from horizontal [°]; 0° = horizontal roof, 90° = vertical wall.
    pub tilt_deg: f64,
    /// Surface azimuth [°] clockwise from north.
    /// Used by autosizing to compute per-surface design-day solar irradiance.
    pub azimuth_deg: f64,
    /// Radiation fraction: `R_film / (R_film + R_outermost_half)` -- dimensionless `[0,1]`.
    ///
    /// Controls how much the true surface temperature deviates from the RC node
    /// temperature. A value of 0.0 means use the node temperature directly (no
    /// exterior film resistance in the conduction path).
    pub rad_frac: f64,
    /// Radiation resistance [K/W]: the exact eliminated-skin (Thévenin)
    /// resistance `R_film·R_half/(R_film + R_half) / area_m2`, where `R_half`
    /// is the adjacent material half-layer resistance. Identity (pinned by
    /// `skin_rad_coupling_uses_parallel_resistance`):
    /// `rad_res_k_w == rad_frac · R_half / area_m2`.
    ///
    /// Deliberately divergent from OCHRE, whose `radiation_res` is the bare
    /// film `R_film/area` with the exact parallel form commented out in its
    /// own source (Envelope.py:258) under a `res_material >> res_film`
    /// assumption. The bare form over-drives the skin temperature whenever
    /// the half-layer conducts comparably to the film (thin siding, stucco,
    /// metal). See docs/alignment/DIVERGENCES.md.
    ///
    /// Converts net surface heat flux (W) to a temperature perturbation on
    /// the exterior surface.
    pub rad_res_k_w: f64,
    /// Terrain- and height-corrected local wind factor applied to the
    /// meteorological wind speed before the live DOE-2 forced-convection
    /// correlation [-] (construction-derived scalar).
    pub local_wind_factor: f64,
    /// DOE-2 exterior surface roughness multiplier `r_f` applied to the forced
    /// convection excess [-] (construction-derived scalar).
    pub roughness_factor: f64,
    /// Baseline exterior film conductance `G_base` baked into the RC network's
    /// static exterior film resistance [W/K]: `area / r_film_exterior`.
    ///
    /// The live per-step convection delta is measured relative to this
    /// conductance so the A-matrix never rebuilds.
    pub baseline_conductance_w_k: f64,
    /// Solar absorptance [-] (0–1). Default 0.70 for opaque surfaces (EnergyPlus
    /// Material IDD default), 0.05 for radiant barriers.
    pub absorptance: f64,
    /// Boundary type for per-component heat flow tracking.
    /// `None` means the surface is not attributed to a named component category.
    pub boundary_category: Option<BoundaryCategory>,
    /// Window U-factor [W/(m²·K)]; 0.0 for opaque surfaces (which have RC nodes).
    /// The rated Step-1 decomposition supplies the zone-side resistance for the
    /// live exterior-skin balance and its sky-longwave correction.
    pub u_factor_w_m2_k: f64,
    /// Site-average combined exterior film coefficient h_out [W/(m^2*K)] for
    /// fenestration, computed from boundary input r_film_exterior at build time.
    /// This is the baseline whose conductance residual the live exterior-skin
    /// balance applies. 0.0 for opaque surfaces. ASHRAE HoF 2021 Ch. 15, Table 1.
    pub h_out_w_m2_k: f64,
    /// The sky-dome diffuse view factor of the surface's geometric overhang, in
    /// `[0, 1]`; `1.0` for every opaque surface and unshaded window. The window
    /// exterior LWR correction scales its sky coefficient by this, leaving the
    /// opaque LWR branches untouched.
    pub sky_dome_factor: f64,
}

/// Index mappings derived from the state-space model structure.
///
/// These map zone IDs to row/column indices in the discretized A_d, B_d, C, D
/// matrices. Constructed by `build_default_solvers` from the RC network topology
/// during model assembly -- not user-supplied configuration.
#[derive(Debug, Clone, Default)]
pub struct StateSpaceWiring {
    pub zone_state_indices: HashMap<ZoneId, usize>,
    pub zone_output_indices: HashMap<ZoneId, usize>,
    pub zone_sensible_input_indices: HashMap<ZoneId, usize>,
    pub outdoor_temp_input_indices: Vec<usize>,
    /// B-matrix columns driving ground-connected boundaries [°C].
    /// Each entry is a column index in B_ext. The parallel vec
    /// `ground_drivers` holds the driver for each column.
    pub ground_temp_input_indices: Vec<usize>,
    /// Ground driver for each entry in `ground_temp_input_indices`.
    ///
    /// Same length as `ground_temp_input_indices`. Legacy Kusuda drivers are
    /// evaluated from the weather parameters at their depth; Kiva interface
    /// drivers read their domain face's coupled interface temperature.
    pub ground_drivers: Vec<GroundDriver>,
    /// B-matrix columns carrying indoor air temperature [°C] as an external input.
    ///
    /// Empty in the standard RC topology where zone air nodes are internal states
    /// (coupled through the A-matrix). Only populated when a model routes indoor
    /// temperature as a fixed external boundary via B-matrix columns.
    /// Used by `initialize_steady_state()` to set initial boundary conditions.
    pub indoor_temp_input_indices: Vec<usize>,
    pub solar_input_indices: HashMap<u32, usize>,
    /// Zone air node thermal capacitance [J/K] per conditioned zone.
    ///
    /// Populated from the zone air node's diagonal capacitance in the RC network
    /// during model assembly. Used by `integrate_inner` to compute per-step energy
    /// balance residuals without re-deriving from the A/C matrices each timestep.
    pub c_zone_j_k: HashMap<ZoneId, f64>,
    /// Per-node thermal capacitance [J/K] for all internal RC nodes.
    ///
    /// Includes zone air nodes, wall-layer nodes, and interior mass nodes.
    /// Populated during `assemble_building_rc` and forwarded through
    /// `solver_builder.rs` to the solver. Used by `integrate_inner` to compute
    /// the full-system energy balance: `Σ C_i × ΔT_i / dt` over all thermal nodes
    /// rather than just zone air nodes. This enables a mathematically exact
    /// closure check that accounts for wall-mass energy redistribution,
    /// conduction through the A-matrix, and all B_d column contributions.
    ///
    /// Reference: EnergyPlus Engineering Reference "Basis for the Zone and Air
    /// System Integration" — the heat balance method requires that the sum of
    /// all thermal energy flows across the system boundary equals the rate of
    /// change of stored energy in all thermal capacitances.
    pub node_capacitances: HashMap<NodeId, f64>,
    /// NodeId → state-vector row index.
    ///
    /// Maps each internal RC node to its row in the state vector `x`. Precomputed
    /// during `assemble_building_rc` from `internal_node_order`.
    pub node_index: HashMap<NodeId, usize>,
}

#[derive(Debug, Clone)]
pub struct ThermalSolverConfig {
    /// Primary conditioned zone for diagnostics and HVAC port lookups.
    pub indoor_zone_id: ZoneId,
    /// Window solar properties keyed by surface_id.
    ///
    /// When a surface_id appears in both `solar_input_indices` and `window_properties`,
    /// the thermal solver applies the EnergyPlus IAM correction (angle-of-incidence
    /// modifier) to beam radiation and a hemispherical average IAM to diffuse and
    /// reflected radiation before multiplying by SHGC and area.
    ///
    /// Surfaces absent from this map are treated as opaque; opaque solar gain
    /// is delivered via [`ExteriorSurfaceInfo::absorptance`] in `exterior_surfaces`.
    pub window_properties: HashMap<u32, WindowSolarProperties>,
    /// Map from window surface_id to the zone it belongs to.
    /// Used by the interior solar distribution to route transmitted solar
    /// to the correct zone's interior surfaces. Every multi-zone window must
    /// have a wired owning zone so per-zone and aggregate solar stay complete.
    pub window_zone_ids: HashMap<u32, ZoneId>,
    /// The window surface ids, sorted ascending. The diffuse distribution's
    /// window shares accumulate in this order: a HashMap's per-process
    /// iteration order would vary the float accumulation bit by bit and
    /// break the bit-exact goldens.
    pub window_ids_sorted: Vec<u32>,
    /// Exterior surfaces for LWR and opaque solar gain.
    pub exterior_surfaces: Vec<ExteriorSurfaceInfo>,
    /// Per-zone interior surface configurations for intra-zone LW radiation.
    ///
    /// Empty = no interior LW correction (backward-compatible default).
    /// When populated, the solver calls [`crate::interior_longwave_linearised_w`] for each zone
    /// using the current zone air temperature as the linearisation point and accumulates
    /// the net surface fluxes into the corresponding `input_index` entries in `u`.
    pub interior_lwr_zones: Vec<InteriorLwrZoneConfig>,
    /// Per-zone interior solar distribution (works in both StarMesh and ScriptF modes).
    pub interior_solar_zones: Vec<InteriorSolarZoneConfig>,
    /// Per-zone infiltration methods. Zones not listed default to zero ACH.
    /// Uses a `Vec` instead of `HashMap` for cache-friendly hot-loop iteration.
    pub infiltration: Vec<(ZoneId, InfiltrationMethod)>,
    /// Supply duct leakage during fan operation [m³/s].
    ///
    /// Standalone, non-DSE models only. The ASHRAE 152 duct distribution
    /// efficiency path already folds duct-leakage infiltration into its load
    /// factor, so HPXML-built dwellings leave this at `0.0` to avoid
    /// double-counting. A programmatic `ThermalSolver` caller that models
    /// ducts without DSE sets the absolute supply leakage flow here; zero
    /// means no adjustment is applied.
    pub supply_duct_leakage_m3_s: f64,
    /// Return duct leakage during fan operation [m³/s].
    ///
    /// See [`Self::supply_duct_leakage_m3_s`]: standalone non-DSE models only,
    /// `0.0` for HPXML-built dwellings. Zero means no adjustment is applied.
    pub return_duct_leakage_m3_s: f64,
    pub ventilation_flow_m3_s: f64,
    pub ventilation: MechanicalVentilationParams,
    /// Natural ventilation through operable windows, keyed by the served zone.
    /// Empty disables the feature (default). The legacy single-zone build
    /// populates only `indoor_zone_id`; later multi-zone AFN support populates
    /// additional zones without changing this seam.
    pub natural_ventilation: Vec<(ZoneId, NaturalVentilationConfig)>,
    /// Inter-zone doorway buoyancy connections. Empty disables doorway mixing
    /// (default) and preserves the untouched single-zone and closed-partition
    /// solver paths bit-for-bit.
    pub doorways: Vec<DoorwayConfig>,
    /// Whether the dwelling has multi-zone conditioned or floating indoor
    /// spaces. Legacy single-indoor-zone buildings without configured
    /// doorways (including those carrying an attic, garage, or foundation
    /// zone) keep this false and execute the untouched single-zone fast
    /// paths. A configured doorway always activates the coupled multi-zone
    /// paths, even when this flag is unset; read
    /// [`crate::ThermalSolver::is_multi_zone`] rather than this field to
    /// decide whether the multi-zone paths are active.
    pub multi_zone: bool,
    /// Per-boundary conduction diagnostics for BESTEST per-component heat gain tracking.
    pub boundary_diagnostics: Vec<BoundaryDiagnosticInfo>,
    /// Interior longwave radiation method.
    ///
    /// `StarMesh` (default): linearized inter-surface conductances baked into
    /// the A-matrix at construction time. No iterative LWR injection needed.
    /// `ScriptF`: iterative T⁴ radiosity injection each timestep (legacy mode).
    pub interior_lwr_method: crate::boundary_rc::InteriorLwrMethod,
    /// Conditioned interior RC surfaces for the two-sided StarMesh Schur/Norton
    /// TARP convection projection. Empty (the default) disables the projection
    /// entirely; each entry names a Schur-wired surface and its exact
    /// surface-temperature reconstruction map.
    pub interior_convection_surfaces: Vec<InteriorConvectionSurface>,
    /// Exact-T^4 interior longwave and dynamic ISO 15099 window-convection
    /// metadata. Empty (the default) disables both mechanisms.
    pub interior_exchange: InteriorExchangeConfig,
    /// Maximum number of consecutive solver non-convergence events before the
    /// solver falls back to the last-good capacity value for a zone.
    ///
    /// Default 3 consecutive convergence failures is a reasonable signal that
    /// the solver is unable to reach the setpoint under current conditions
    /// (extreme weather, sizing mismatch, or numerical ill-conditioning).
    pub ideal_capacity_degraded_threshold: usize,
    /// Site soil thermal diffusivity [m^2/day] used by every
    /// Kusuda-Achenbach ground-temperature evaluation the solver performs:
    /// the per-depth ground-temperature cache, the steady-state initialization,
    /// and the interior-LWR ground surface warm start. Defaults to
    /// [`hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`]; a
    /// non-finite or non-positive value is rejected by
    /// [`crate::ThermalSolver::new`].
    pub soil_diffusivity_m2_per_day: f64,
    /// Solver-owned 2D Kiva ground domains, in deterministic snapshot order.
    pub ground_domains: Vec<KivaGroundDomainConfig>,
    /// HARES exterior-face paths coupled to Kiva ground domain faces.
    pub ground_interfaces: Vec<GroundInterface>,
}

impl ThermalSolverConfig {
    /// Whether the coupled multi-zone paths are active: the explicit
    /// multi-zone flag or any configured doorway connection.
    #[must_use]
    pub(crate) fn multi_zone_active(&self) -> bool {
        self.multi_zone || !self.doorways.is_empty()
    }

    /// Validates structural invariants that are otherwise only discoverable
    /// by reading two files side by side. Called by [`crate::ThermalSolver::new`]
    /// with the assembled model's dimensions so mis-wiring fails fast with
    /// the offending surface named, instead of silently double-injecting or
    /// dropping a surface's flux.
    ///
    /// Checks, per exterior surface: finite non-negative area (zero is the
    /// inert-surface marker used by synthetic test buildings — every flux
    /// term scales with area and vanishes), finite tilt and azimuth,
    /// emissivity in (0, 1], absorptance in [0, 1], `rad_frac` in [0, 1]
    /// with a finite non-negative `rad_res_k_w`, finite non-negative
    /// `local_wind_factor` and `baseline_conductance_w_k`, positive finite
    /// `roughness_factor`, and state/input indices within the model
    /// dimensions. Across surfaces: `surface_id` uniqueness
    /// (a duplicate breaks irradiance lookup). `input_index` and
    /// `state_index` are NOT checked for uniqueness here: multiple exterior
    /// faces of one assembly legitimately share a mass node, and surfaces
    /// without their own injection column (windows, fallback-R walls)
    /// legitimately share a zone's sensible-heat column, which is additive.
    /// True double-registration of a dedicated injection column is checked
    /// against the wiring in [`crate::ThermalSolver::new`].
    pub fn validate(&self, n_states: usize, n_inputs: usize) -> std::result::Result<(), String> {
        let mut seen_surface_ids = std::collections::HashSet::new();
        for info in &self.exterior_surfaces {
            let surface = format!("exterior surface {}", info.surface_id);
            // Area 0 is the legitimate "inert surface" marker used by
            // synthetic test buildings (all flux terms scale with area and
            // vanish); negative or non-finite area is a wiring error.
            if !info.area_m2.is_finite() || info.area_m2 < 0.0 {
                return Err(format!(
                    "{surface}: area must be finite and non-negative, got {}",
                    info.area_m2
                ));
            }
            if !(info.emissivity.is_finite() && 0.0 < info.emissivity && info.emissivity <= 1.0) {
                return Err(format!(
                    "{surface}: emissivity must be in (0, 1], got {}",
                    info.emissivity
                ));
            }
            if !info.absorptance.is_finite() || !(0.0..=1.0).contains(&info.absorptance) {
                return Err(format!(
                    "{surface}: solar absorptance must be in [0, 1], got {}",
                    info.absorptance
                ));
            }
            if !info.tilt_deg.is_finite() {
                return Err(format!(
                    "{surface}: tilt_deg must be finite, got {}",
                    info.tilt_deg
                ));
            }
            if !info.azimuth_deg.is_finite() {
                return Err(format!(
                    "{surface}: azimuth_deg must be finite, got {}",
                    info.azimuth_deg
                ));
            }
            if !info.local_wind_factor.is_finite() || info.local_wind_factor < 0.0 {
                return Err(format!(
                    "{surface}: local_wind_factor must be finite and non-negative, got {}",
                    info.local_wind_factor
                ));
            }
            if !info.roughness_factor.is_finite() || info.roughness_factor <= 0.0 {
                return Err(format!(
                    "{surface}: roughness_factor must be finite and positive, got {}",
                    info.roughness_factor
                ));
            }
            if !info.baseline_conductance_w_k.is_finite() || info.baseline_conductance_w_k < 0.0 {
                return Err(format!(
                    "{surface}: baseline_conductance_w_k must be finite and non-negative, got {}",
                    info.baseline_conductance_w_k
                ));
            }
            if !info.rad_frac.is_finite() || !(0.0..=1.0).contains(&info.rad_frac) {
                return Err(format!(
                    "{surface}: rad_frac must be in [0, 1], got {}",
                    info.rad_frac
                ));
            }
            if !info.rad_res_k_w.is_finite() || info.rad_res_k_w < 0.0 {
                return Err(format!(
                    "{surface}: rad_res_k_w must be finite and non-negative, got {}",
                    info.rad_res_k_w
                ));
            }
            if !info.sky_dome_factor.is_finite() || !(0.0..=1.0).contains(&info.sky_dome_factor) {
                return Err(format!(
                    "{surface}: sky_dome_factor must be finite and in [0, 1], got {}",
                    info.sky_dome_factor
                ));
            }
            if info.state_index >= n_states {
                return Err(format!(
                    "{surface}: state_index {} out of range (model has {n_states} states)",
                    info.state_index
                ));
            }
            if info.input_index >= n_inputs {
                return Err(format!(
                    "{surface}: input_index {} out of range (model has {n_inputs} inputs)",
                    info.input_index
                ));
            }
            if !seen_surface_ids.insert(info.surface_id) {
                return Err(format!(
                    "{surface}: duplicate surface_id in exterior_surfaces \
                     (double registration)"
                ));
            }
        }
        for (&surface_id, window) in &self.window_properties {
            window.validate(surface_id)?;
        }
        let mut seen_diagnostic_indices = std::collections::HashSet::new();
        for (idx, surface) in self.interior_convection_surfaces.iter().enumerate() {
            let label = format!("interior convection surface {idx}");
            if let Some(diagnostic_index) = surface.diagnostic_index {
                if diagnostic_index >= self.boundary_diagnostics.len() {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} out of range ({} diagnostics)",
                        self.boundary_diagnostics.len()
                    ));
                }
                if !matches!(
                    self.boundary_diagnostics[diagnostic_index],
                    BoundaryDiagnosticInfo::RCNode { .. }
                ) {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} does not name an RC-node diagnostic"
                    ));
                }
                if !seen_diagnostic_indices.insert(diagnostic_index) {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} is shared by multiple interior convection surfaces"
                    ));
                }
            }
            if surface.surface_input_col >= n_inputs {
                return Err(format!(
                    "{label}: surface_input_col {} out of range (model has {n_inputs} inputs)",
                    surface.surface_input_col
                ));
            }
            if surface.zone_input_col >= n_inputs {
                return Err(format!(
                    "{label}: zone_input_col {} out of range (model has {n_inputs} inputs)",
                    surface.zone_input_col
                ));
            }
            if surface.zone_state_row >= n_states {
                return Err(format!(
                    "{label}: zone_state_row {} out of range (model has {n_states} states)",
                    surface.zone_state_row
                ));
            }
            if !surface.area_m2.is_finite() || surface.area_m2 <= 0.0 {
                return Err(format!(
                    "{label}: area must be finite and positive, got {}",
                    surface.area_m2
                ));
            }
            if !surface.tilt_deg.is_finite() {
                return Err(format!(
                    "{label}: tilt_deg must be finite, got {}",
                    surface.tilt_deg
                ));
            }
            if !surface.h_static_w_m2_k.is_finite() || surface.h_static_w_m2_k < 0.0 {
                return Err(format!(
                    "{label}: h_static must be finite and non-negative, got {}",
                    surface.h_static_w_m2_k
                ));
            }
            if !surface.r_th_k_w.is_finite() || surface.r_th_k_w <= 0.0 {
                return Err(format!(
                    "{label}: r_th must be finite and positive, got {}",
                    surface.r_th_k_w
                ));
            }
            for &(_, weight) in surface
                .temp_from_state
                .iter()
                .chain(&surface.temp_from_ext)
                .chain(&surface.cross_surface_inputs)
            {
                if !weight.is_finite() {
                    return Err(format!(
                        "{label}: reconstruction weight {weight} is not finite"
                    ));
                }
            }
            for &(row, _) in &surface.temp_from_state {
                if row >= n_states {
                    return Err(format!(
                        "{label}: temp_from_state row {row} out of range (model has {n_states} states)"
                    ));
                }
            }
            for &(col, _) in surface
                .temp_from_ext
                .iter()
                .chain(&surface.cross_surface_inputs)
            {
                if col >= n_inputs {
                    return Err(format!(
                        "{label}: reconstruction input col {col} out of range (model has {n_inputs} inputs)"
                    ));
                }
            }
        }
        self.validate_interior_exchange(n_states, n_inputs)?;
        for (idx, interface) in self.ground_interfaces.iter().enumerate() {
            let label = format!("ground interface {idx}");
            if !matches!(interface.driver, GroundDriver::KivaInterface { .. }) {
                return Err(format!(
                    "{label}: driver {:?} is not a KivaInterface driver",
                    interface.driver
                ));
            }
            if interface.state_index >= n_states {
                return Err(format!(
                    "{label}: state_index {} out of range (model has {n_states} states)",
                    interface.state_index
                ));
            }
            if !interface.conductance_w_k.is_finite() || interface.conductance_w_k <= 0.0 {
                return Err(format!(
                    "{label}: conductance_w_k must be finite and positive, got {}",
                    interface.conductance_w_k
                ));
            }
            if let Some(reconstruction) = &interface.reconstruction {
                for &(row, weight) in &reconstruction.temp_from_state {
                    if row >= n_states || !weight.is_finite() {
                        return Err(format!(
                            "{label}: reconstruction state row {row} or weight {weight} is invalid"
                        ));
                    }
                }
                for &(col, weight) in reconstruction
                    .temp_from_ext
                    .iter()
                    .chain(&reconstruction.cross_sources)
                {
                    if col >= n_inputs || !weight.is_finite() {
                        return Err(format!(
                            "{label}: reconstruction input column {col} or weight {weight} is invalid"
                        ));
                    }
                }
            }
        }
        for (idx, setup) in self.ground_domains.iter().enumerate() {
            for (field, value) in [
                (
                    "floor_surface_resistance_m2_k_w",
                    setup.floor_surface_resistance_m2_k_w,
                ),
                (
                    "wall_surface_resistance_m2_k_w",
                    setup.wall_surface_resistance_m2_k_w,
                ),
            ] {
                if !value.is_finite() || value < 0.0 {
                    return Err(format!(
                        "ground domain {idx}: {field} must be finite and non-negative, got \
                         {value}"
                    ));
                }
            }
            if !setup.local_wind_factor.is_finite() || setup.local_wind_factor < 0.0 {
                return Err(format!(
                    "ground domain {idx}: local_wind_factor must be finite and non-negative, \
                     got {}",
                    setup.local_wind_factor
                ));
            }
        }
        {
            let mut seen_nv_zones = HashSet::new();
            for (zone, _) in &self.natural_ventilation {
                if !seen_nv_zones.insert(*zone) {
                    return Err(format!(
                        "natural ventilation registers zone {} more than once",
                        zone.0
                    ));
                }
            }
        }
        {
            let mut seen_connections = HashSet::new();
            for (index, doorway) in self.doorways.iter().enumerate() {
                if doorway.connection_id.trim().is_empty() {
                    return Err(format!("doorway {index}: connection_id must not be empty"));
                }
                if !seen_connections.insert(doorway.connection_id.as_str()) {
                    return Err(format!(
                        "duplicate doorway connection_id '{}'",
                        doorway.connection_id
                    ));
                }
                if doorway.zone_a == doorway.zone_b {
                    return Err(format!(
                        "doorway '{}': connects zone {} to itself",
                        doorway.connection_id, doorway.zone_a.0
                    ));
                }
                if !doorway.width_m.is_finite() || doorway.width_m <= 0.0 {
                    return Err(format!(
                        "doorway '{}': width_m must be finite and positive, got {}",
                        doorway.connection_id, doorway.width_m
                    ));
                }
                if !doorway.height_m.is_finite() || doorway.height_m <= 0.0 {
                    return Err(format!(
                        "doorway '{}': height_m must be finite and positive, got {}",
                        doorway.connection_id, doorway.height_m
                    ));
                }
                if !doorway.discharge_coefficient.is_finite()
                    || doorway.discharge_coefficient <= 0.0
                    || doorway.discharge_coefficient > 1.0
                {
                    return Err(format!(
                        "doorway '{}': discharge_coefficient must be finite and in (0, 1], got {}",
                        doorway.connection_id, doorway.discharge_coefficient
                    ));
                }
                match &doorway.open_fraction {
                    DoorwayOpenFraction::Constant(fraction) => {
                        if !fraction.is_finite() || !(0.0..=1.0).contains(fraction) {
                            return Err(format!(
                                "doorway '{}': open_fraction must be finite and in [0, 1], got {fraction}",
                                doorway.connection_id
                            ));
                        }
                    }
                    DoorwayOpenFraction::Schedule(schedule) => {
                        if !schedule.is_stateless() {
                            return Err(format!(
                                "doorway '{}': open_fraction schedule must be stateless",
                                doorway.connection_id
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl ThermalSolverConfig {
    /// The natural-ventilation configuration serving `zone_id`, when one is
    /// registered. The legacy single-zone build populates only its primary
    /// indoor zone.
    #[must_use]
    pub fn natural_ventilation_for(&self, zone_id: ZoneId) -> Option<&NaturalVentilationConfig> {
        self.natural_ventilation
            .iter()
            .find(|(zone, _)| *zone == zone_id)
            .map(|(_, config)| config)
    }

    /// The natural-ventilation configuration serving the legacy primary zone
    /// (`indoor_zone_id`), when one is registered.
    #[must_use]
    pub fn primary_natural_ventilation(&self) -> Option<&NaturalVentilationConfig> {
        self.natural_ventilation_for(self.indoor_zone_id)
    }

    /// Whether either nonlinear interior-exchange projection has configured
    /// surfaces (exact-T^4 longwave or dynamic window convection). The
    /// pre-projection input background and its checkpoint field are needed
    /// whenever any nonlinear interior exchange is active.
    #[must_use]
    pub fn has_nonlinear_interior_exchange(&self) -> bool {
        !self.interior_convection_surfaces.is_empty() || self.interior_exchange.is_active()
    }

    /// Structural validation of the interior-exchange wiring: reconstruction
    /// indices in range, physical area/emissivity/geometry, enclosures forming
    /// a contiguous partition of the radiation surfaces, and window entries
    /// coherent with the radiation surface they name.
    fn validate_interior_exchange(
        &self,
        n_states: usize,
        n_inputs: usize,
    ) -> std::result::Result<(), String> {
        let exchange = &self.interior_exchange;
        for (idx, surface) in exchange.radiation_surfaces.iter().enumerate() {
            let label = format!("interior radiation surface {idx}");
            if surface.input_col >= n_inputs {
                return Err(format!(
                    "{label}: input_col {} out of range (model has {n_inputs} inputs)",
                    surface.input_col
                ));
            }
            if !surface.area_m2.is_finite() || surface.area_m2 <= 0.0 {
                return Err(format!(
                    "{label}: area must be finite and positive, got {}",
                    surface.area_m2
                ));
            }
            if !(surface.emissivity.is_finite()
                && surface.emissivity >= 0.0
                && surface.emissivity <= 1.0)
            {
                return Err(format!(
                    "{label}: emissivity must be in [0, 1], got {}",
                    surface.emissivity
                ));
            }
            if !surface.r_th_k_w.is_finite() || surface.r_th_k_w <= 0.0 {
                return Err(format!(
                    "{label}: r_th must be finite and positive, got {}",
                    surface.r_th_k_w
                ));
            }
            for &(_, weight) in surface
                .temp_from_state
                .iter()
                .chain(&surface.temp_from_ext)
                .chain(&surface.cross_surface_inputs)
            {
                if !weight.is_finite() {
                    return Err(format!(
                        "{label}: reconstruction weight {weight} is not finite"
                    ));
                }
            }
            for &(row, _) in &surface.temp_from_state {
                if row >= n_states {
                    return Err(format!(
                        "{label}: temp_from_state row {row} out of range (model has {n_states} states)"
                    ));
                }
            }
            for &(col, _) in surface
                .temp_from_ext
                .iter()
                .chain(&surface.cross_surface_inputs)
            {
                if col >= n_inputs {
                    return Err(format!(
                        "{label}: reconstruction input col {col} out of range (model has {n_inputs} inputs)"
                    ));
                }
            }
        }
        let mut next_start = 0_usize;
        for (idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
            if enclosure.surface_len == 0 {
                return Err(format!(
                    "interior radiation enclosure {idx}: surface_len must be positive"
                ));
            }
            if enclosure.surface_start != next_start {
                return Err(format!(
                    "interior radiation enclosure {idx}: surface_start {} does not follow the previous range ending at {next_start}",
                    enclosure.surface_start
                ));
            }
            let end = enclosure
                .surface_start
                .checked_add(enclosure.surface_len)
                .ok_or_else(|| format!("interior radiation enclosure {idx}: range overflows"))?;
            if end > exchange.radiation_surfaces.len() {
                return Err(format!(
                    "interior radiation enclosure {idx}: range {}..{end} exceeds {} surfaces",
                    enclosure.surface_start,
                    exchange.radiation_surfaces.len()
                ));
            }
            next_start = end;
        }
        if next_start != exchange.radiation_surfaces.len() {
            return Err(format!(
                "interior radiation enclosures cover {next_start} of {} surfaces",
                exchange.radiation_surfaces.len()
            ));
        }
        let mut seen_window_cols = std::collections::HashSet::new();
        let mut seen_window_diagnostics = std::collections::HashSet::new();
        for (idx, window) in exchange.window_surfaces.iter().enumerate() {
            let label = format!("window interior convection surface {idx}");
            if let Some(diagnostic_index) = window.diagnostic_index {
                if diagnostic_index >= self.boundary_diagnostics.len() {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} out of range ({} diagnostics)",
                        self.boundary_diagnostics.len()
                    ));
                }
                if !matches!(
                    self.boundary_diagnostics[diagnostic_index],
                    BoundaryDiagnosticInfo::SteadyState {
                        category: BoundaryCategory::Window,
                        ..
                    }
                ) {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} does not name a window diagnostic"
                    ));
                }
                if !seen_window_diagnostics.insert(diagnostic_index) {
                    return Err(format!(
                        "{label}: diagnostic_index {diagnostic_index} is shared by multiple windows"
                    ));
                }
            }
            if window.zone_state_row >= n_states {
                return Err(format!(
                    "{label}: zone_state_row {} out of range (model has {n_states} states)",
                    window.zone_state_row
                ));
            }
            if window.zone_input_col >= n_inputs {
                return Err(format!(
                    "{label}: zone_input_col {} out of range (model has {n_inputs} inputs)",
                    window.zone_input_col
                ));
            }
            if window.surface_input_col >= n_inputs {
                return Err(format!(
                    "{label}: surface_input_col {} out of range (model has {n_inputs} inputs)",
                    window.surface_input_col
                ));
            }
            if !seen_window_cols.insert(window.surface_input_col) {
                return Err(format!(
                    "{label}: surface_input_col {} is shared by multiple windows",
                    window.surface_input_col
                ));
            }
            if !window.area_m2.is_finite() || window.area_m2 <= 0.0 {
                return Err(format!(
                    "{label}: area must be finite and positive, got {}",
                    window.area_m2
                ));
            }
            if !window.tilt_deg.is_finite() {
                return Err(format!(
                    "{label}: tilt_deg must be finite, got {}",
                    window.tilt_deg
                ));
            }
            if !(window.height_m.is_finite() && window.height_m > 0.0) {
                return Err(format!(
                    "{label}: height_m must be finite and positive, got {}",
                    window.height_m
                ));
            }
            if !window.h_static_w_m2_k.is_finite() || window.h_static_w_m2_k < 0.0 {
                return Err(format!(
                    "{label}: h_static must be finite and non-negative, got {}",
                    window.h_static_w_m2_k
                ));
            }
            let surface = exchange
                .radiation_surfaces
                .get(window.radiation_surface_index)
                .ok_or_else(|| {
                    format!(
                        "{label}: radiation_surface_index {} out of range ({} surfaces)",
                        window.radiation_surface_index,
                        exchange.radiation_surfaces.len()
                    )
                })?;
            if surface.input_col != window.surface_input_col {
                return Err(format!(
                    "{label}: surface_input_col {} differs from its radiation surface's input_col {}",
                    window.surface_input_col, surface.input_col
                ));
            }
        }
        Ok(())
    }

    /// A solver configuration around `indoor_zone_id`, the conditioned
    /// zone, with no surfaces, infiltration or ventilation registered yet.
    #[must_use]
    pub fn new(indoor_zone_id: ZoneId) -> Self {
        Self {
            indoor_zone_id,
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: Vec::new(),
            interior_lwr_zones: Vec::new(),
            interior_solar_zones: Vec::new(),
            infiltration: Vec::new(),
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            boundary_diagnostics: Vec::new(),
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_convection_surfaces: Vec::new(),
            interior_exchange: InteriorExchangeConfig::default(),
            ideal_capacity_degraded_threshold: 3,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ThermalSolverError {
    #[error("invalid zone mapping: zone {zone:?} is missing from {field}")]
    MissingZoneMapping { zone: ZoneId, field: &'static str },
    #[error(
        "indoor zone {id:?} is not registered in zone_state_indices; registered zones: {registered:?}"
    )]
    IndoorZoneIdNotRegistered { id: ZoneId, registered: Vec<ZoneId> },
    #[error(
        "zone {zone_id:?} state index {index} is out of bounds for state dimension {state_dim}"
    )]
    ZoneStateIndexOutOfBounds {
        zone_id: ZoneId,
        index: usize,
        state_dim: usize,
    },
    #[error(
        "zone {zone_id:?} is registered in zone_state_indices but absent from env.zones; \
         zones in env: {present_zones:?}"
    )]
    ZoneNotInEnvironment {
        zone_id: ZoneId,
        present_zones: Vec<ZoneId>,
    },
    #[error("failed to initialize steady-state vector: {0}")]
    Initialization(String),
    #[error(
        "zone {zone_id:?} capacitance {capacitance_j_k:.3e} J/K too small for steady-state pinning: \
            the RC network or discretization parameters need attention"
    )]
    SingularInitialization {
        zone_id: ZoneId,
        capacitance_j_k: f64,
    },
    /// A coupling site's coefficient is non-finite or negative, or its column
    /// does not directly drive the observed state. Scheduled-flow residuals can
    /// make `h` signed, but B_eff must remain finite and non-negative, and any
    /// continuous injection must directly drive the observed state. Checked
    /// once at construction for the base model and every scheduled-flow variant.
    #[error(
        "{site}: state {state_index}'s coupling column has coefficient \
         b = {coefficient}, which must be finite and non-negative and the column \
         must directly inject into the observed state, so the coupled solve \
         is not guaranteed to preserve the physical column orientation"
    )]
    CouplingCoefficientInvalid {
        site: String,
        state_index: usize,
        coefficient: f64,
    },
    #[error("{0}")]
    Configuration(String),
    /// A snapshot handed to `restore_state` does not describe a state this
    /// solver can hold.
    #[error("invalid thermal snapshot: {0}")]
    InvalidSnapshot(String),
    /// A mechanical ventilation recovery efficiency outside `[0, 1]`.
    #[error("{kind} ventilation recovery efficiency {value} is outside [0, 1]")]
    InvalidVentilationRecovery { kind: &'static str, value: f64 },
    /// A mechanical ventilation flow that is not finite and non-negative.
    #[error("mechanical ventilation flow {value} m3/s must be finite and >= 0")]
    InvalidVentilationFlow { value: f64 },
    /// An operable-window open-fraction override outside the unit interval.
    #[error("natural-ventilation open-fraction override {value} must be finite and in [0, 1]")]
    InvalidOpenFractionOverride { value: f64 },
    /// A DC-gain autosizing solve failed for `zone`.
    #[error("autosizing failed for zone {zone:?}: {detail}")]
    AutosizeFailed { zone: ZoneId, detail: String },
    /// A caller-supplied thermal state vector that does not match the solver.
    #[error("invalid thermal state vector: {0}")]
    InvalidStateVector(String),
    /// One zone was requested to hit two different ideal-capacity targets.
    #[error("conflicting ideal-capacity targets for zone {zone:?}: {first:?} and {second:?}")]
    ConflictingIdealCapacityTargets {
        zone: ZoneId,
        first: super::ideal_multi_zone::IdealCapacityTarget,
        second: super::ideal_multi_zone::IdealCapacityTarget,
    },
    /// A comfort band's cooling bound does not exceed its heating bound.
    #[error(
        "invalid ideal-capacity comfort band for zone {zone:?}: cooling bound {cooling_c} \
         must exceed heating bound {heating_c}"
    )]
    InvalidIdealCapacityBand {
        zone: ZoneId,
        heating_c: f64,
        cooling_c: f64,
    },
    /// An ideal-capacity target named a zone absent from the solver wiring.
    #[error("ideal-capacity target zone {zone:?} is not registered in the solver wiring")]
    IdealCapacityZoneNotRegistered { zone: ZoneId },
    /// The coupled multi-zone ideal-capacity solve failed closed.
    #[error("coupled ideal-capacity solve failed: {detail}")]
    IdealCapacitySolveFailed { detail: String },
}

pub type Result<T> = std::result::Result<T, ThermalSolverError>;

/// Window solar injection totals from the per-step window solar pass.
///
/// Splitting the two reporting quantities: the zone's energy balance is
/// driven by `injected_w`, the reported "Window Transmitted Solar Gain (W)"
/// column is `through_glass_w` (OCHRE Envelope.py:1160 reports the
/// through-glass flux under that name).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WindowSolarTotals {
    /// Total window solar reaching the zone (W): the through-glass
    /// (transmitted) flux plus the inward-flowing share of the
    /// glass-absorbed flux.
    pub injected_w: f64,
    /// Through-glass (transmitted) window solar (W) only:
    /// `area × transmittance × POA` per window, before the interior
    /// distribution's leave-back-out share.
    pub through_glass_w: f64,
}

/// Per-zone envelope component gains (W) for one modelled zone.
///
/// Values use the same sign convention as [`EnvelopeComponentGains`]:
/// positive means heat flowing into the zone. `interzone_heat_gain_w` is the
/// committed doorway buoyancy sensible exchange net into this zone, and
/// `interzone_partition_heat_gain_w` is the inside-face convection from closed
/// inter-zone partitions into this zone.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ZoneEnvelopeGains {
    /// Through-glass transmitted solar only, matching the legacy output
    /// column and per-zone envelope-load metric.
    pub window_solar_w: f64,
    /// Transmitted solar plus the inward-flowing glass-absorbed share, the
    /// energy-conserving injection into this zone.
    pub window_injected_w: f64,
    pub wall_heat_gain_w: f64,
    pub floor_heat_gain_w: f64,
    pub roof_heat_gain_w: f64,
    pub window_heat_gain_w: f64,
    pub internal_mass_heat_gain_w: f64,
    pub interzone_partition_heat_gain_w: f64,
    pub interzone_heat_gain_w: f64,
    pub infiltration_w: f64,
    pub ventilation_w: f64,
    pub natural_ventilation_w: f64,
    pub interior_lwr_w: f64,
    pub internal_gain_w: f64,
    pub hvac_heating_w: f64,
    pub hvac_cooling_w: f64,
    pub zone_air_balance_residual_w: f64,
}

/// Per-timestep envelope component gains (W) for output/diagnostics.
///
/// Values are signed: positive = heat flowing INTO the indoor zone, except
/// for the documented aggregate and gross-flux diagnostics.
/// `opaque_solar_lwr_w`, `opaque_solar_w`, and `exterior_lwr_w` are gross
/// exterior-skin fluxes (outside-face balance drivers, OCHRE "Ext. Solar/LWR
/// Gain"); `interior_lwr_w` is gross exchange activity; `jacket_loss_w` and
/// `duct_loss_w` include modeled unconditioned zones. None of those are
/// indoor-only net zone loads; see their field docs.
/// Populated after each `resolve()` call; read via [`crate::ThermalSolver::component_gains`].
/// `Clone` is a manual impl: `clone` builds the exhaustive literal and
/// `clone_from` copies in place (the Vecs' capacities reused), the form
/// the observer's recycled solver capture writes through.
#[derive(Debug, Default)]
pub struct EnvelopeComponentGains {
    /// Total window solar reaching the zone (W): the through-glass (transmitted)
    /// flux plus the inward-flowing share of the glass-absorbed flux. This is
    /// the energy-conserving injection total; the transmitted-only flux is
    /// `window_through_glass_w`.
    pub window_solar_w: f64,
    /// Through-glass (transmitted) window solar (W) only:
    /// `area × transmittance × POA` per window, before the interior
    /// distribution's leave-back-out share. This is OCHRE's
    /// "Window Transmitted Solar Gain (W)" definition (Envelope.py:1160:
    /// `surface.transmitted_gain = solar_gain * surface.transmittance`) and
    /// the value HARES reports under that column name.
    pub window_through_glass_w: f64,
    /// Opaque exterior surface solar + LWR combined — the absorbed gross
    /// at the exterior skins, summed over both application paths
    /// (iterative and non-iterative).
    /// This is the *gross* radiant flux absorbed at the exterior skin — the
    /// outside-face heat balance driver (EnergyPlus ERM 26.1 — "Outside
    /// Surface Heat Balance"; reported by OCHRE as "{boundary} Ext.
    /// Solar/LWR Gain") — applied as a boundary condition on each surface's
    /// own exterior RC node. It is not a load on the conditioned zone: most
    /// of it re-leaves via exterior convection and sky longwave exchange,
    /// and only a small, time-lagged fraction conducts through to zone air.
    /// For the net delivered heat (the inside-face balance, EnergyPlus ERM
    /// 26.1 — "Inside Heat Balance": Interior Convection) see
    /// `wall_heat_gain_w`, `floor_heat_gain_w`, and `roof_heat_gain_w`.
    pub opaque_solar_lwr_w: f64,
    /// Total interior longwave radiation exchange activity (W).
    /// Computed as Σ|q_i|/2 over all surfaces in the zone, where q_i is the
    /// net LWR flux into surface i. By energy conservation, Σ q_i = 0, so the
    /// signed sum is always zero and useless. The absolute-value sum divided
    /// by 2 (avoiding double-counting each radiative pair) indicates how much
    /// radiation energy is actively being exchanged between surfaces.
    /// For StarMesh mode this is always 0 (radiation is baked into the A-matrix
    /// at construction time and no per-timestep injection occurs).
    pub interior_lwr_w: f64,
    /// Infiltration sensible heat gain (indoor zone only) (W), evaluated at
    /// the committed post-step zone temperature.
    /// After quadrature unbalanced ventilation scaling: `raw_inf * nat_flow_ratio`;
    /// additive combination leaves the component unscaled.
    pub infiltration_w: f64,
    /// Forced mechanical ventilation sensible heat gain (indoor zone only) (W),
    /// evaluated at the committed post-step zone temperature.
    /// For unbalanced systems this is the forced component of the configured
    /// combination (`sqrt(nat^2 + forced^2)` quadrature or `nat + forced`
    /// additive). OCHRE may report this differently.
    pub ventilation_w: f64,
    /// Natural ventilation sensible heat gain (W), evaluated at the committed
    /// post-step zone temperature.
    pub natural_ventilation_w: f64,
    /// Combined infiltration + ventilation sensible gain (W), evaluated at the
    /// committed post-step zone temperature.
    /// `= rho * sqrt(nat^2 + forced^2) * cp * delta_T` for the default
    /// quadrature combination, or `rho * (nat + forced) * cp * delta_T` for the
    /// additive combination.
    /// Compare this to OCHRE's sum of infiltration + forced + natural ventilation.
    pub combined_airflow_sensible_w: f64,
    /// Total convective sensible gains from all equipment ports (HVAC + appliances) (W).
    /// Only the convective portion that goes directly to zone air.
    pub port_convective_w: f64,
    /// Total radiant sensible gains from equipment ports distributed to surfaces (W).
    /// Distributed via E+ TMULT method; some reaches zone air via radiation_frac split.
    pub port_radiant_w: f64,
    /// Total short-wave (visible light) gains from equipment ports (W),
    /// absorbed by the surfaces as transmitted diffuse solar is.
    pub port_shortwave_w: f64,
    /// HVAC heating contribution to the indoor zone (W).
    pub hvac_heating_w: f64,
    /// HVAC cooling contribution to the indoor zone (W).
    pub hvac_cooling_w: f64,
    /// Non-HVAC internal gains (appliances, lighting, occupancy) (W).
    /// Equals the `InternalGain` category total for the indoor zone:
    /// convective, long-wave radiant and short-wave.
    pub internal_gain_w: f64,
    /// Equipment jacket/shell losses summed across all zone accumulators (W).
    /// Water heaters and boilers in unconditioned zones deposit losses into that
    /// zone's accumulator; this field captures all zones (water heater skin loss,
    /// boiler shell loss, etc.).
    pub jacket_loss_w: f64,
    /// Equipment jacket/shell losses deposited into the indoor zone only (W).
    /// This is the jacket-loss term in the Indoor net-sensible balance.
    pub indoor_jacket_loss_w: f64,
    /// Per-zone jacket loss breakdown (W) -- zone ID → sensible watts.
    /// Gated by `observe` feature; complements the aggregate `jacket_loss_w`
    /// for verifying equipment in unconditioned zones produces expected output.
    #[cfg(feature = "observe")]
    pub jacket_loss_by_zone: Vec<(ZoneId, f64)>,
    /// Duct distribution diagnostic (W): the signed duct loss in the active
    /// delivery direction (positive heating, negative cooling), zero when the
    /// duct zone adds heat against that direction. The physical duct-zone
    /// deposit stays in the port accumulators and zone energy balance.
    pub duct_loss_w: f64,
    /// Dehumidifier sensible heat gain to the indoor zone (W).
    /// Standalone dehumidifiers are zone HVAC equipment (EnergyPlus Eng. Ref.,
    /// Zone Equipment and Zone Forced Air Units), not passive internal gains.
    pub hvac_dehumidification_w: f64,
    /// Sequential-allocation residual ideal capacity delivered to the indoor
    /// zone (W). Enters the zone balance like the other port categories but is
    /// not a physical HVAC delivery, so it stays out of `hvac_heating_w` /
    /// `hvac_cooling_w` and every consumer of them. Its dedicated output
    /// column is observe-only; net sensible zone input also reads this field.
    pub residual_ideal_hvac_w: f64,
    /// Per-zone infiltration sensible heat gains (W), evaluated at each zone's
    /// committed post-step temperature.
    /// `infiltration_w` is the indoor-zone alias for backward compatibility.
    pub infiltration_by_zone: Vec<(ZoneId, f64)>,
    /// Per-zone interior LWR total exchange activity (W) (Σ|q_i|/2 per zone).
    /// See [`Self::interior_lwr_w`] for the physical meaning.
    pub interior_lwr_by_zone: Vec<(ZoneId, f64)>,
    /// Per-zone envelope component gains, sorted by zone id. The legacy
    /// fields mirrored by these records remain indoor aliases on single-zone
    /// models and sum only the conditioned zones on multi-zone models when
    /// the solver was built with a conditioned-zone list.
    pub by_zone: Vec<(ZoneId, ZoneEnvelopeGains)>,
    /// Net sensible heat delivered from wall-boundary interior surfaces to
    /// zone air (W) -- the inside-face convection term (EnergyPlus ERM 26.1 --
    /// "Inside Heat Balance": Interior Convection; TARP per Walton 1983),
    /// i.e. the time-lagged result of exterior solar, LWR, and ΔT conduction
    /// drivers (OCHRE's "Wall Heat Gain - Indoor").
    pub wall_heat_gain_w: f64,
    /// Net sensible heat delivered from floor-boundary interior surfaces to
    /// zone air (W) (OCHRE's "Floor Heat Gain - Indoor").
    pub floor_heat_gain_w: f64,
    /// Net sensible heat delivered from roof-boundary interior surfaces to
    /// zone air (W) (OCHRE's "Roof Heat Gain - Indoor").
    pub roof_heat_gain_w: f64,
    /// Net sensible heat delivered from window interior surfaces to zone
    /// air (W) (convection; transmitted solar is reported separately as
    /// `window_solar_w`).
    pub window_heat_gain_w: f64,
    /// Net sensible heat delivered from internal-mass surfaces to zone air (W).
    pub internal_mass_heat_gain_w: f64,
    /// Zone air heat-balance residual (W) for the indoor zone:
    /// `stored_w - scale * ((A_d - I)[zone, :] x_prev + B_eff[zone, :] u_eff)`
    /// with `stored_w = C_zone * (T_next - T_prev) / dt`, `scale = C_zone / dt`,
    /// and the effective input `u_eff = u + sum_k q_k e_{c_k}` on the Woodbury
    /// path, plus the committed doorway response `G f` when mixing is active.
    /// The matrix exchange uses the active model's discrete state equation
    /// (A_d - I row + environmental B_d columns). The coupling terms read the
    /// committed corrections that actually stepped, so the zone closes to
    /// machine precision without double-counting a scheduled flow variant's
    /// folded conductance or omitting the direct input's within-step RC
    /// absorption. Diagnostic only.
    pub zone_air_balance_residual_w: f64,
    /// Absorbed opaque exterior solar (W) -- the full skin-absorbed flux
    /// `α·A·POA`, summed over both application paths. The non-iterative
    /// path (rad_frac == 0) injects the full absorbed flux directly
    /// (solar.rs); the iterative path (rad_frac > 0) accumulates its
    /// absorbed solar per surface during the exterior-radiation solve
    /// (longwave.rs), separate from the rad_frac-scaled share injected into
    /// the RC node. OCHRE parity: "{boundary} Ext. Solar Gain (W)". For the
    /// per-surface split see `ExtSurfaceDiag::solar_absorbed_w`
    /// (`observe_detailed`).
    pub opaque_solar_w: f64,
    /// Net exterior longwave radiation exchange at the opaque skins (W),
    /// summed over both application paths: positive when the environment
    /// (air + sky) radiates more into the surface than the surface emits —
    /// typically negative on clear nights. OCHRE parity: "{boundary} Ext.
    /// LWR Gain (W)". A gross exterior-skin quantity (EnergyPlus ERM 26.1 —
    /// "Outside Surface Heat Balance"), not a net load on the conditioned
    /// zone. For the per-surface split see `ExtSurfaceDiag`
    /// (`observe_detailed` feature).
    pub exterior_lwr_w: f64,
    /// Window exterior LWR beyond U-factor assumption (W).
    /// When T_sky < T_air (clear night), windows radiate more to sky than the
    /// U-factor (which assumes T_sky ≈ T_air) accounts for. This field tracks
    /// that additional cooling. Negative = cooling. Zero when T_sky = T_air.
    /// Ref: Walton (1983); E+ Eng.Ref "External Longwave Radiation"; ASHRAE HoF 2021 Ch. 15.
    pub window_exterior_lwr_w: f64,
    /// Outdoor driving temperature used this timestep [°C].
    pub driving_outdoor_temp_c: f64,
    /// Ground driving temperature used this timestep [°C].
    pub driving_ground_temp_c: f64,
    /// Total combined air flow rate (infiltration + ventilation) [m³/s].
    pub total_airflow_m3_s: f64,
    /// Raw AIM-2 infiltration flow rate before ventilation interaction [m³/s].
    pub raw_infiltration_m3_s: f64,
    /// Forced mechanical ventilation flow rate [m³/s].
    pub forced_vent_m3_s: f64,
    /// Natural ventilation flow rate [m³/s].
    pub natural_vent_m3_s: f64,
    /// Natural ventilation AFN exchange solved from the pressure balance [m3/s].
    #[cfg(feature = "observe")]
    pub natural_ventilation_afn_m3_s: f64,
    /// The Warren & Parkins (1985) single-sided floor [m3/s], or zero when
    /// its applicability conditions are not met.
    #[cfg(feature = "observe")]
    pub natural_ventilation_single_sided_floor_m3_s: f64,
    /// Whether the single-sided floor exceeded the solved AFN exchange.
    #[cfg(feature = "observe")]
    pub natural_ventilation_floor_active: bool,
    /// The solved zone reference pressure (Pa).
    #[cfg(feature = "observe")]
    pub natural_ventilation_zone_pressure_pa: f64,
    /// The converged mass-balance residual [kg/s].
    #[cfg(feature = "observe")]
    pub natural_ventilation_mass_residual_kg_s: f64,
    /// Newton iterations taken by the mass balance.
    #[cfg(feature = "observe")]
    pub natural_ventilation_iterations: f64,
    /// The requested opening fraction before the HVAC interlock this step.
    #[cfg(feature = "observe")]
    pub natural_ventilation_scheduled_open_fraction: f64,
    /// The opening fraction actually fed to the AFN after the HVAC interlock.
    #[cfg(feature = "observe")]
    pub natural_ventilation_open_fraction_eff: f64,
    /// Whether the HVAC interlock forced the windows closed on a step whose
    /// requested fraction was positive.
    #[cfg(feature = "observe")]
    pub natural_ventilation_hvac_interlocked: bool,
    /// Whether any indoor space-conditioning unit had a direct call or a
    /// positive ideal-capacity delivery this step.
    #[cfg(feature = "observe")]
    pub natural_ventilation_hvac_delivery_call: bool,
    /// Total safeguarded-Newton iterations spent solving the iterative-path
    /// exterior skins this step (`rad_frac > 0` surfaces). Exact per-surface
    /// point memo hits perform no Newton evaluations and contribute zero.
    /// Zero when the step has no iterative-path exterior surface.
    #[cfg(feature = "observe")]
    pub skin_solver_iterations: u64,
    /// Eliminated-skin surfaces served from the exact per-surface point memo
    /// this step without running the Newton solver.
    #[cfg(feature = "observe")]
    pub skin_solver_memo_hits: u64,
    /// Eliminated-skin surfaces that fell back from the local certified fast
    /// path to the full-bracket safeguarded-Newton solver this step.
    #[cfg(feature = "observe")]
    pub skin_solver_full_bracket_fallbacks: u64,
    /// Largest certified exterior-skin bracket width this step (K) over the
    /// iterative-path surfaces. The safeguarded-Newton kernel certifies a
    /// width at or below `1e-10 K` (or an exact zero root, reported as
    /// `0.0`). Zero when no iterative-path surface exists.
    #[cfg(feature = "observe")]
    pub max_skin_bracket_k: f64,
    /// Largest absolute residual `|f(T_skin)|` this step (K) over the
    /// iterative-path surfaces' live solar + longwave + dynamic-convection
    /// skin balance. Zero when no iterative-path surface exists.
    #[cfg(feature = "observe")]
    pub max_skin_residual_k: f64,
    /// Outdoor moist-air density used for infiltration/ventilation mass flow conversion [kg/m³].
    /// Computed per timestep from outdoor T, P, and humidity ratio via ASHRAE HoF 2021 Ch.1 Eq.28.
    /// Included in diagnostic CSV (verbosity ≥ 4) for altitude-aware density verification.
    pub air_density_kg_m3: f64,
    /// Per-exterior-surface energy diagnostics (solar absorbed, LWR, surface temp).
    /// Parallel to `ThermalSolverConfig::exterior_surfaces`.
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub ext_surface_diag: Vec<ExtSurfaceDiag>,
    /// Per-interior-surface diagnostics (surface temp, LWR flux).
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub int_surface_diag: Vec<IntSurfaceDiag>,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub window_solar_diag: Vec<WindowSolarDiag>,
}

impl Clone for EnvelopeComponentGains {
    /// The fresh form: every field cloned, the struct literal exhaustive
    /// (a field added to this struct breaks this literal, and the
    /// in-place `clone_from` extends in the same edit).
    #[allow(clippy::too_many_lines)]
    fn clone(&self) -> Self {
        Self {
            window_solar_w: self.window_solar_w,
            window_through_glass_w: self.window_through_glass_w,
            opaque_solar_lwr_w: self.opaque_solar_lwr_w,
            interior_lwr_w: self.interior_lwr_w,
            infiltration_w: self.infiltration_w,
            ventilation_w: self.ventilation_w,
            natural_ventilation_w: self.natural_ventilation_w,
            combined_airflow_sensible_w: self.combined_airflow_sensible_w,
            port_convective_w: self.port_convective_w,
            port_radiant_w: self.port_radiant_w,
            port_shortwave_w: self.port_shortwave_w,
            hvac_heating_w: self.hvac_heating_w,
            hvac_cooling_w: self.hvac_cooling_w,
            internal_gain_w: self.internal_gain_w,
            jacket_loss_w: self.jacket_loss_w,
            indoor_jacket_loss_w: self.indoor_jacket_loss_w,
            #[cfg(feature = "observe")]
            jacket_loss_by_zone: self.jacket_loss_by_zone.clone(),
            duct_loss_w: self.duct_loss_w,
            hvac_dehumidification_w: self.hvac_dehumidification_w,
            residual_ideal_hvac_w: self.residual_ideal_hvac_w,
            infiltration_by_zone: self.infiltration_by_zone.clone(),
            interior_lwr_by_zone: self.interior_lwr_by_zone.clone(),
            by_zone: self.by_zone.clone(),
            wall_heat_gain_w: self.wall_heat_gain_w,
            floor_heat_gain_w: self.floor_heat_gain_w,
            roof_heat_gain_w: self.roof_heat_gain_w,
            window_heat_gain_w: self.window_heat_gain_w,
            internal_mass_heat_gain_w: self.internal_mass_heat_gain_w,
            zone_air_balance_residual_w: self.zone_air_balance_residual_w,
            opaque_solar_w: self.opaque_solar_w,
            exterior_lwr_w: self.exterior_lwr_w,
            window_exterior_lwr_w: self.window_exterior_lwr_w,
            driving_outdoor_temp_c: self.driving_outdoor_temp_c,
            driving_ground_temp_c: self.driving_ground_temp_c,
            total_airflow_m3_s: self.total_airflow_m3_s,
            raw_infiltration_m3_s: self.raw_infiltration_m3_s,
            forced_vent_m3_s: self.forced_vent_m3_s,
            natural_vent_m3_s: self.natural_vent_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_afn_m3_s: self.natural_ventilation_afn_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_single_sided_floor_m3_s: self
                .natural_ventilation_single_sided_floor_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_floor_active: self.natural_ventilation_floor_active,
            #[cfg(feature = "observe")]
            natural_ventilation_zone_pressure_pa: self.natural_ventilation_zone_pressure_pa,
            #[cfg(feature = "observe")]
            natural_ventilation_mass_residual_kg_s: self.natural_ventilation_mass_residual_kg_s,
            #[cfg(feature = "observe")]
            natural_ventilation_iterations: self.natural_ventilation_iterations,
            #[cfg(feature = "observe")]
            natural_ventilation_scheduled_open_fraction: self
                .natural_ventilation_scheduled_open_fraction,
            #[cfg(feature = "observe")]
            natural_ventilation_open_fraction_eff: self.natural_ventilation_open_fraction_eff,
            #[cfg(feature = "observe")]
            natural_ventilation_hvac_interlocked: self.natural_ventilation_hvac_interlocked,
            #[cfg(feature = "observe")]
            natural_ventilation_hvac_delivery_call: self.natural_ventilation_hvac_delivery_call,
            #[cfg(feature = "observe")]
            skin_solver_iterations: self.skin_solver_iterations,
            #[cfg(feature = "observe")]
            skin_solver_memo_hits: self.skin_solver_memo_hits,
            #[cfg(feature = "observe")]
            skin_solver_full_bracket_fallbacks: self.skin_solver_full_bracket_fallbacks,
            #[cfg(feature = "observe")]
            max_skin_bracket_k: self.max_skin_bracket_k,
            #[cfg(feature = "observe")]
            max_skin_residual_k: self.max_skin_residual_k,
            air_density_kg_m3: self.air_density_kg_m3,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            ext_surface_diag: self.ext_surface_diag.clone(),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            int_surface_diag: self.int_surface_diag.clone(),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            window_solar_diag: self.window_solar_diag.clone(),
        }
    }

    /// Copies `source` over `self` in place: the per-zone and per-surface
    /// Vecs are reused (`Vec::clone_from` keeps their capacity when it
    /// suffices) and the scalars are overwritten, so a steady-state copy
    /// allocates nothing. The observer's solver capture is the consumer:
    /// the capture's recycled slot writes through this instead of
    /// replacing the struct, in the same discipline as `Telemetry`'s and
    /// `DomainUpdate`'s in-place copies.
    #[allow(clippy::too_many_lines)]
    fn clone_from(&mut self, source: &Self) {
        self.window_solar_w = source.window_solar_w;
        self.window_through_glass_w = source.window_through_glass_w;
        self.opaque_solar_lwr_w = source.opaque_solar_lwr_w;
        self.interior_lwr_w = source.interior_lwr_w;
        self.infiltration_w = source.infiltration_w;
        self.ventilation_w = source.ventilation_w;
        self.natural_ventilation_w = source.natural_ventilation_w;
        self.combined_airflow_sensible_w = source.combined_airflow_sensible_w;
        self.port_convective_w = source.port_convective_w;
        self.port_radiant_w = source.port_radiant_w;
        self.port_shortwave_w = source.port_shortwave_w;
        self.hvac_heating_w = source.hvac_heating_w;
        self.hvac_cooling_w = source.hvac_cooling_w;
        self.internal_gain_w = source.internal_gain_w;
        self.jacket_loss_w = source.jacket_loss_w;
        self.indoor_jacket_loss_w = source.indoor_jacket_loss_w;
        #[cfg(feature = "observe")]
        self.jacket_loss_by_zone
            .clone_from(&source.jacket_loss_by_zone);
        self.duct_loss_w = source.duct_loss_w;
        self.hvac_dehumidification_w = source.hvac_dehumidification_w;
        self.residual_ideal_hvac_w = source.residual_ideal_hvac_w;
        self.infiltration_by_zone
            .clone_from(&source.infiltration_by_zone);
        self.interior_lwr_by_zone
            .clone_from(&source.interior_lwr_by_zone);
        self.by_zone.clone_from(&source.by_zone);
        self.wall_heat_gain_w = source.wall_heat_gain_w;
        self.floor_heat_gain_w = source.floor_heat_gain_w;
        self.roof_heat_gain_w = source.roof_heat_gain_w;
        self.window_heat_gain_w = source.window_heat_gain_w;
        self.internal_mass_heat_gain_w = source.internal_mass_heat_gain_w;
        self.zone_air_balance_residual_w = source.zone_air_balance_residual_w;
        self.opaque_solar_w = source.opaque_solar_w;
        self.exterior_lwr_w = source.exterior_lwr_w;
        self.window_exterior_lwr_w = source.window_exterior_lwr_w;
        self.driving_outdoor_temp_c = source.driving_outdoor_temp_c;
        self.driving_ground_temp_c = source.driving_ground_temp_c;
        self.total_airflow_m3_s = source.total_airflow_m3_s;
        self.raw_infiltration_m3_s = source.raw_infiltration_m3_s;
        self.forced_vent_m3_s = source.forced_vent_m3_s;
        self.natural_vent_m3_s = source.natural_vent_m3_s;
        #[cfg(feature = "observe")]
        {
            self.natural_ventilation_afn_m3_s = source.natural_ventilation_afn_m3_s;
            self.natural_ventilation_single_sided_floor_m3_s =
                source.natural_ventilation_single_sided_floor_m3_s;
            self.natural_ventilation_floor_active = source.natural_ventilation_floor_active;
            self.natural_ventilation_zone_pressure_pa = source.natural_ventilation_zone_pressure_pa;
            self.natural_ventilation_mass_residual_kg_s =
                source.natural_ventilation_mass_residual_kg_s;
            self.natural_ventilation_iterations = source.natural_ventilation_iterations;
            self.natural_ventilation_scheduled_open_fraction =
                source.natural_ventilation_scheduled_open_fraction;
            self.natural_ventilation_open_fraction_eff =
                source.natural_ventilation_open_fraction_eff;
            self.natural_ventilation_hvac_interlocked = source.natural_ventilation_hvac_interlocked;
            self.natural_ventilation_hvac_delivery_call =
                source.natural_ventilation_hvac_delivery_call;
            self.skin_solver_iterations = source.skin_solver_iterations;
            self.skin_solver_memo_hits = source.skin_solver_memo_hits;
            self.skin_solver_full_bracket_fallbacks = source.skin_solver_full_bracket_fallbacks;
            self.max_skin_bracket_k = source.max_skin_bracket_k;
            self.max_skin_residual_k = source.max_skin_residual_k;
        }
        self.air_density_kg_m3 = source.air_density_kg_m3;
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            self.ext_surface_diag.clone_from(&source.ext_surface_diag);
            self.int_surface_diag.clone_from(&source.int_surface_diag);
            self.window_solar_diag.clone_from(&source.window_solar_diag);
        }
    }
}

/// Per-exterior-surface energy diagnostic snapshot.
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct ExtSurfaceDiag {
    pub surface_id: u32,
    pub category: Option<BoundaryCategory>,
    /// Solar absorbed at the exterior face [W] = absorptance × area × POA.
    pub solar_absorbed_w: f64,
    /// Net exterior longwave radiation gain [W] (negative = cooling to sky).
    pub lwr_gain_w: f64,
    /// Converged exterior surface temperature [°C].
    pub surface_temp_c: f64,
    /// Net heat applied to the RC node [W]: the rad_frac-scaled live skin
    /// flux for eliminated-skin surfaces, or the linearised longwave exchange
    /// plus explicit live convection delta for direct-node surfaces.
    pub injected_w: f64,
    /// Exterior film coefficient as received from boundary film resistance [W/(m²·K)].
    /// This is the raw computed value before the guard threshold is applied.
    pub h_out_computed_w_m2_k: f64,
    /// Effective exterior film coefficient after guard threshold [W/(m²·K)].
    /// May differ from `h_out_computed_w_m2_k` when the computed value is below
    /// the 1.0 W/(m²·K) natural convection floor and the ASHRAE fallback (34.0)
    /// is substituted.
    pub h_out_effective_w_m2_k: f64,
    /// Whether the ASHRAE fallback was triggered (computed h_out < 1.0).
    pub h_out_fallback_triggered: bool,
}

/// Per-interior-surface diagnostic snapshot.
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct IntSurfaceDiag {
    /// Interpolated interior surface temperature [°C].
    /// = radiation_frac × T_node + (1 - radiation_frac) × T_zone.
    pub surface_temp_c: f64,
    /// Net interior LWR flux for this surface [W].
    pub lwr_flux_w: f64,
}

/// Per-window solar diagnostic snapshot.
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowSolarDiag {
    pub surface_id: u32,
    /// Beam POA after IAM correction [W/m²].
    pub poa_beam_w_m2: f64,
    /// Diffuse POA after IAM correction [W/m²].
    pub poa_diffuse_w_m2: f64,
    /// Beam IAM factor (0–1).
    pub iam_beam: f64,
    /// Diffuse IAM factor (0–1).
    pub iam_diffuse: f64,
    /// Transmitted beam solar [W].
    pub transmitted_beam_w: f64,
    /// Transmitted diffuse solar [W].
    pub transmitted_diffuse_w: f64,
    /// Absorbed inward-flowing solar [W] (glass absorptance × N_i × area × POA).
    pub absorbed_zone_w: f64,
    /// SHGC used for this window.
    pub shgc: f64,
    /// The declared geometric beam sunlit fraction (`1.0` when unshaded). It
    /// reports the surface's geometric overhang factor and does not imply that
    /// an external solar override applied it.
    pub f_beam: f64,
    /// The declared geometric sky-dome factor (`1.0` when unshaded). It reports
    /// the surface's geometric overhang factor and does not imply that an
    /// external solar override applied it.
    pub f_sky_dome: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_props(shgc: f64, transmittance: f64) -> WindowSolarProperties {
        WindowSolarProperties {
            shgc,
            winter_shgc: shgc,
            u_factor_w_m2_k: 1.8,
            area_m2: 2.0,
            transmittance,
            winter_transmittance: transmittance,
            radiation_frac: 0.2,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, shgc),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        }
    }

    /// A window's SHGC must be at least its transmittance: SHGC decomposes
    /// into the transmitted share plus an absorbed share, so the inverted
    /// pair is self-contradictory configuration. The check covers both
    /// seasons' pairs (the per-step path reads only the active season's).
    #[test]
    fn window_solar_properties_reject_shgc_below_transmittance() {
        assert!(window_props(0.5, 0.4).validate(42).is_ok());
        // Exactly equal (within the epsilon the per-step check used) passes.
        assert!(window_props(0.4, 0.4).validate(42).is_ok());

        let bad_summer = window_props(0.3, 0.4);
        let err = bad_summer
            .validate(7)
            .expect_err("an inverted summer pair must fail");
        assert!(err.to_string().contains("7"), "names the surface: {err}");
        assert!(
            err.to_string().contains("summer"),
            "names the season: {err}"
        );

        let mut bad_winter = window_props(0.5, 0.4);
        bad_winter.winter_shgc = 0.3;
        bad_winter.winter_transmittance = 0.4;
        let err = bad_winter
            .validate(7)
            .expect_err("an inverted winter pair must fail");
        assert!(
            err.to_string().contains("winter"),
            "names the season: {err}"
        );

        // A non-finite SHGC satisfies no comparison: rejected.
        let err = window_props(f64::NAN, 0.4)
            .validate(7)
            .expect_err("a non-finite SHGC must fail");
        assert!(err.to_string().contains("7"), "names the surface: {err}");

        // Infinite equal optics pass the ordering check, but their derived
        // absorptance is NaN and must still fail closed.
        let err = window_props(f64::INFINITY, f64::INFINITY)
            .validate(7)
            .expect_err("a non-finite derived absorptance must fail");
        assert!(err.contains("summer"), "names the season: {err}");
        assert!(err.contains("absorptance"), "names the optics: {err}");
    }

    /// `radiation_frac` is the inward-flowing fraction `N_i`. A zero, negative,
    /// non-finite or out-of-range value leaves the derived glass absorptance
    /// `(SHGC - τ) / N_i` undefined or unphysical, so it must fail closed at
    /// construction, naming the surface.
    #[test]
    fn window_solar_properties_reject_invalid_radiation_frac() {
        for (label, n_i) in [
            ("zero", 0.0),
            ("negative zero", -0.0),
            ("negative", -0.5),
            ("above one", 1.5),
            ("nan", f64::NAN),
            ("infinity", f64::INFINITY),
        ] {
            let mut win = window_props(0.5, 0.4);
            win.radiation_frac = n_i;
            let err = match win.validate(9) {
                Ok(()) => panic!("{label} radiation_frac must be rejected"),
                Err(err) => err,
            };
            assert!(err.contains("9"), "{label}: names the surface: {err}");
            assert!(
                err.contains("radiation_frac"),
                "{label}: names the field: {err}"
            );
        }

        // `N_i = 1.0` is the upper bound, and `SHGC == τ` with positive `N_i`
        // yields zero glass absorptance; both are physical.
        let mut win = window_props(0.5, 0.4);
        win.radiation_frac = 1.0;
        assert!(win.validate(1).is_ok());
        let mut win = window_props(0.4, 0.4);
        win.radiation_frac = 0.3;
        assert!(win.validate(1).is_ok());
    }

    /// A glazing whose diffuse-weighted back-absorption `τ_diffuse + α_sol`
    /// exceeds 1 would sink more than all incident diffuse in the enclosure
    /// balance. It must fail closed, naming the season and the offending
    /// optics; the exact boundary passes, and a normal-incidence `τ + α_sol`
    /// above 1 is allowed (the EnergyPlus Step 4/5 polynomials reach 1.0214).
    #[test]
    fn window_solar_properties_reject_unrealizable_diffuse_absorptance() {
        let shgc = 0.6_f64;
        let transmittance = 0.4_f64;
        let g = hares_physics::solar::GlazingCurve::from_u_shgc(1.8, shgc).diffuse_iam();
        let boundary_n_i = (shgc - transmittance) / (1.0 - transmittance * g);

        let mut win = window_props(shgc, transmittance);
        win.radiation_frac = boundary_n_i;
        assert!(
            win.validate(3).is_ok(),
            "the exact diffuse realizability boundary must be accepted"
        );
        // This fixture also has normal-incidence `τ + α_sol > 1`, proving the
        // bound is checked on the diffuse-weighted sum only.
        assert!(transmittance + (shgc - transmittance) / boundary_n_i > 1.0);

        // The tolerance admits roundoff at the physical boundary, but not a
        // materially over-limit construction.
        win.radiation_frac = (shgc - transmittance) / (1.0 + 0.5e-12 - transmittance * g);
        assert!(
            win.validate(3).is_ok(),
            "roundoff inside the 1e-12 tolerance must be accepted"
        );
        win.radiation_frac = (shgc - transmittance) / (1.0 + 2.0e-12 - transmittance * g);
        assert!(
            win.validate(3).is_err(),
            "an excess beyond the 1e-12 tolerance must be rejected"
        );

        win.radiation_frac = boundary_n_i * 0.9;
        let err = win
            .validate(3)
            .expect_err("over-limit diffuse absorptance must fail");
        assert!(err.contains("3"), "names the surface: {err}");
        assert!(err.contains("summer"), "names the season: {err}");
        assert!(
            err.contains("absorptance"),
            "names the offending optics: {err}"
        );

        // The same bound is enforced on the winter optics.
        let mut win = window_props(0.6, 0.4);
        win.winter_shgc = 0.9;
        win.winter_transmittance = 0.2;
        win.radiation_frac = 0.5;
        let err = win
            .validate(3)
            .expect_err("over-limit winter optics must fail");
        assert!(err.contains("winter"), "names the season: {err}");
    }

    #[test]
    fn window_solar_properties_accept_energyplus_high_shgc_optics() {
        let shgc = 0.95;
        let u_factor = 3.5;
        let (r_glass, _, _) = hares_physics::solar::window_u_factor_decomposition(u_factor)
            .expect("the EnergyPlus U-factor is in range");
        let (transmittance, n_i) =
            hares_physics::solar::calculate_window_parameters(shgc, u_factor, r_glass);
        let alpha = (shgc - transmittance) / n_i;
        assert!(
            transmittance + alpha > 1.0,
            "this producer pair must exercise normal-incidence tau + alpha above 1: {}",
            transmittance + alpha
        );

        let mut win = window_props(shgc, transmittance);
        win.u_factor_w_m2_k = u_factor;
        win.radiation_frac = n_i;
        win.glazing_curve = hares_physics::solar::GlazingCurve::from_u_shgc(u_factor, shgc);
        assert!(
            win.validate(31).is_ok(),
            "the diffuse-weighted sum remains physical and must be accepted"
        );
    }

    fn valid_exterior_surface(
        surface_id: u32,
        state_index: usize,
        input_index: usize,
    ) -> ExteriorSurfaceInfo {
        ExteriorSurfaceInfo {
            surface_id,
            state_index,
            input_index,
            area_m2: 20.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.375,
            rad_res_k_w: 9.375e-4,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 600.0,
            absorptance: 0.7,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 33.0,
            sky_dome_factor: 1.0,
        }
    }

    #[test]
    fn validate_accepts_well_formed_exterior_surfaces() {
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![
                valid_exterior_surface(1, 0, 1),
                valid_exterior_surface(2, 2, 3),
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(config.validate(4, 6).is_ok());
    }

    #[test]
    fn validate_rejects_duplicate_surface_registration_with_surface_named() {
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![
                valid_exterior_surface(7, 0, 1),
                valid_exterior_surface(7, 2, 3),
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let err = config.validate(4, 6).unwrap_err();
        assert!(
            err.contains("exterior surface 7") && err.contains("duplicate surface_id"),
            "error must name the offending surface, got: {err}"
        );
    }

    #[test]
    fn validate_rejects_duplicate_input_and_state_indices() {
        // Duplicate input_index is NOT rejected here by design: surfaces
        // without a dedicated injection column (windows, fallback-R walls)
        // legitimately share a zone's additive sensible-heat column. The
        // true double-registration check — sharing a DEDICATED column — is
        // wiring-aware and lives in `ThermalSolver::new`.
        let dup_input = ThermalSolverConfig {
            exterior_surfaces: vec![
                valid_exterior_surface(1, 0, 2),
                valid_exterior_surface(2, 3, 2),
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(
            dup_input.validate(6, 6).is_ok(),
            "shared input_index is a wiring-level concern (zone columns are \
             additive); validate must not reject it without the wiring"
        );

        let dup_state = ThermalSolverConfig {
            exterior_surfaces: vec![
                valid_exterior_surface(1, 4, 1),
                valid_exterior_surface(2, 4, 3),
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(
            dup_state.validate(6, 6).is_ok(),
            "shared state_index is a legitimate pattern (multiple faces of one \
             assembly share a mass node) and must not be rejected"
        );
    }

    #[test]
    fn validate_rejects_out_of_range_indices_with_dimensions_named() {
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![valid_exterior_surface(9, 0, 5)],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let err = config.validate(4, 4).unwrap_err();
        assert!(
            err.contains("exterior surface 9") && err.contains("input_index 5 out of range"),
            "error must name the surface and the range, got: {err}"
        );
    }

    #[test]
    fn validate_rejects_non_physical_coupling_parameters() {
        let mut surface = valid_exterior_surface(3, 0, 1);
        surface.rad_frac = 1.5;
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(config.validate(4, 4).unwrap_err().contains("rad_frac"));

        let mut surface = valid_exterior_surface(3, 0, 1);
        surface.area_m2 = -1.0;
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(config.validate(4, 4).unwrap_err().contains("area"));

        let mut surface = valid_exterior_surface(3, 0, 1);
        surface.rad_res_k_w = f64::NAN;
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        assert!(config.validate(4, 4).unwrap_err().contains("rad_res_k_w"));
    }

    /// The window sky correction scales by `sky_dome_factor`, so a value
    /// outside the physical `[0, 1]` view-factor range is a wiring error the
    /// solver must reject before a step rather than silently scale the flux.
    #[test]
    fn validate_rejects_invalid_live_convection_scalars() {
        for (field, mutate) in [
            (
                "local_wind_factor",
                (|s: &mut ExteriorSurfaceInfo| s.local_wind_factor = -0.1)
                    as fn(&mut ExteriorSurfaceInfo),
            ),
            ("local_wind_factor", |s| s.local_wind_factor = f64::NAN),
            ("roughness_factor", |s| s.roughness_factor = 0.0),
            ("roughness_factor", |s| s.roughness_factor = f64::INFINITY),
            ("baseline_conductance_w_k", |s| {
                s.baseline_conductance_w_k = -1.0
            }),
            ("baseline_conductance_w_k", |s| {
                s.baseline_conductance_w_k = f64::NAN
            }),
            ("tilt_deg", |s| s.tilt_deg = f64::NAN),
            ("azimuth_deg", |s| s.azimuth_deg = f64::INFINITY),
        ] {
            let mut surface = valid_exterior_surface(3, 0, 1);
            mutate(&mut surface);
            let config = ThermalSolverConfig {
                exterior_surfaces: vec![surface],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let err = config
                .validate(4, 4)
                .expect_err("invalid convection scalar must fail closed");
            assert!(
                err.contains(field) && err.contains("exterior surface 3"),
                "error must name the field and surface, got: {err}"
            );
        }
        for (field, mutate) in [
            (
                "local_wind_factor",
                (|s: &mut ExteriorSurfaceInfo| s.local_wind_factor = 0.0)
                    as fn(&mut ExteriorSurfaceInfo),
            ),
            ("roughness_factor", |s| s.roughness_factor = 1.0),
            ("baseline_conductance_w_k", |s| {
                s.baseline_conductance_w_k = 0.0
            }),
        ] {
            let mut surface = valid_exterior_surface(3, 0, 1);
            mutate(&mut surface);
            let config = ThermalSolverConfig {
                exterior_surfaces: vec![surface],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            assert!(
                config.validate(4, 4).is_ok(),
                "valid boundary value for {field} must pass validation"
            );
        }
    }

    #[test]
    fn validate_rejects_non_physical_sky_dome_factor() {
        for bad in [1.5, -0.1, f64::NAN, f64::INFINITY] {
            let mut surface = valid_exterior_surface(3, 0, 1);
            surface.sky_dome_factor = bad;
            let config = ThermalSolverConfig {
                exterior_surfaces: vec![surface],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            assert!(
                config
                    .validate(4, 4)
                    .unwrap_err()
                    .contains("sky_dome_factor"),
                "sky_dome_factor {bad} must be rejected naming the field"
            );
        }
        for good in [0.0, 0.5, 1.0] {
            let mut surface = valid_exterior_surface(3, 0, 1);
            surface.sky_dome_factor = good;
            let config = ThermalSolverConfig {
                exterior_surfaces: vec![surface],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            assert!(
                config.validate(4, 4).is_ok(),
                "sky_dome_factor {good} is physical and must validate"
            );
        }
    }

    #[test]
    fn validate_accepts_zero_emissivity_radiation_enclosure() {
        let radiation_surfaces = (0..2)
            .map(|input_col| InteriorRadiationSurface {
                input_col,
                area_m2: 20.0,
                emissivity: 0.0,
                r_th_k_w: 1.0,
                temp_from_state: Vec::new(),
                temp_from_ext: Vec::new(),
                cross_surface_inputs: Vec::new(),
            })
            .collect();
        let config = ThermalSolverConfig {
            interior_exchange: InteriorExchangeConfig {
                radiation_surfaces,
                radiation_enclosures: vec![InteriorRadiationEnclosure {
                    surface_start: 0,
                    surface_len: 2,
                }],
                window_surfaces: Vec::new(),
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        assert!(
            config.validate(1, 2).is_ok(),
            "zero-emissivity surfaces disable radiative exchange; they are not invalid geometry"
        );
    }

    #[test]
    fn mechanical_ventilation_params_fields_accessible() {
        let params = MechanicalVentilationParams {
            zone_flow_m3_s: HashMap::from([(ZoneId(1), 0.035)]),
            flow_schedule_col: None,
            zone_flow_schedule_cols: Vec::new(),
            flow_models: Vec::new(),
            balanced: true,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            sensible_recovery_efficiency: 0.75,
            latent_recovery_efficiency: 0.50,
            scheduled_combination: ScheduledVentilationCombination::Additive,
        };

        assert_eq!(params.zone_flow_m3_s[&ZoneId(1)], 0.035);
        assert!(params.balanced);
        assert_eq!(
            params.mechanical_direction,
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced
        );
        assert_eq!(params.sensible_recovery_efficiency, 0.75);
        assert_eq!(params.latent_recovery_efficiency, 0.50);

        let default = MechanicalVentilationParams::default();
        assert!(default.zone_flow_m3_s.is_empty());
        assert!(!default.balanced);
        assert_eq!(
            default.mechanical_direction,
            hares_physics::duct_model::MechanicalVentilationDirection::Unknown
        );
        assert_eq!(default.sensible_recovery_efficiency, 0.0);
        assert_eq!(default.latent_recovery_efficiency, 0.0);
        assert_eq!(
            default.scheduled_combination,
            ScheduledVentilationCombination::Quadrature
        );
    }

    /// OpenStudio-HPXML computes
    /// `open_window_area = window_area * fraction_operable * 0.5 * 0.2`.
    /// The convenience constructor's openable area times the runtime open
    /// fraction must reproduce that product with no double-applied operable
    /// fraction.
    #[test]
    fn from_window_area_matches_the_openstudio_hpxml_open_area() {
        let total_window_area_m2 = 10.0_f64;
        let expected = total_window_area_m2
            * NaturalVentilationConfig::DEFAULT_FRACTION_OPERABLE
            * 0.5
            * NaturalVentilationConfig::DEFAULT_OPEN_FRACTION;
        let config = NaturalVentilationConfig::from_window_area(total_window_area_m2);
        let openable = config.openings[0].openable_area_m2;
        let actual = openable * config.open_fraction;
        assert!(
            (expected - actual).abs() < 1e-9,
            "open area {actual} does not match OpenStudio-HPXML {expected}"
        );
        // The default operable fraction is the ANSI/RESNET/ICC 301 value, so
        // the open area is exactly 0.067 * window area.
        assert!((actual - total_window_area_m2 * 0.067).abs() < 1e-9);
    }
}
