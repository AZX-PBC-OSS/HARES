//! Port contribution types, port slots, and port declarations.
//!
//! Ports are the interface through which equipment communicates thermal,
//! electrical, and fluid contributions to the envelope solver.

use std::collections::{HashMap, HashSet};

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::{
    BusId, CoreCapabilities, DomainId, EndUse, FluidNodeId, FluidType, FuelType, HaresError,
    LoopId, ZoneId,
};

pub const CUSTOM_PAYLOAD_LEN: usize = 16;

/// Classification of a thermal contribution's physical origin.
///
/// Used to partition `ThermalAccumulator::sensible_by_category`,
/// `radiant_by_category`, and `latent_by_category` without allocating. The
/// ordinal of each variant must match its index in those arrays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThermalCategory {
    /// Intentional zone heating (HVAC systems).
    HvacHeating,
    /// Intentional zone cooling (HVAC systems).
    HvacCooling,
    /// Waste heat from appliances, lighting, occupancy.
    #[default]
    InternalGain,
    /// Equipment shell/jacket losses (water heaters, boilers).
    JacketLoss,
    /// Distribution system inefficiency (duct losses).
    DuctLoss,
    /// Standalone dehumidifier: intentional mechanical moisture removal.
    /// EnergyPlus classifies the ZoneDehumidifier as zone HVAC equipment, not
    /// an internal gain source (Eng. Ref., Zone Equipment and Zone Forced Air Units).
    HvacDehumidification,
    /// Virtual ideal capacity that covers the unserved share of a partially
    /// served zone (the sequential-allocation residual). Enters the zone
    /// balance like any other sensible injection but is not a physical HVAC
    /// delivery: it is excluded from delivered telemetry, COP, duct
    /// activation, and equipment thermal-consistency checks.
    ResidualIdealHvac,
}

impl ThermalCategory {
    /// Array index for per-category storage. Must be kept in sync with the
    /// variant ordering and `THERMAL_CATEGORY_COUNT`.
    #[inline]
    pub fn index(self) -> usize {
        match self {
            ThermalCategory::HvacHeating => 0,
            ThermalCategory::HvacCooling => 1,
            ThermalCategory::InternalGain => 2,
            ThermalCategory::JacketLoss => 3,
            ThermalCategory::DuctLoss => 4,
            ThermalCategory::HvacDehumidification => 5,
            ThermalCategory::ResidualIdealHvac => 6,
        }
    }
}

/// Number of `ThermalCategory` variants -- size of the per-category array.
pub const THERMAL_CATEGORY_COUNT: usize = 7;

/// Whether equipment acts as a heat source (injects heat into the fluid) or a
/// heat sink (extracts heat from the fluid).
///
/// Used to sign fluid port contributions so that `net_power_w` correctly
/// reflects the algebraic sum of heat injected and extracted, rather than
/// conflating both with the same sign convention.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HeatTransferDirection {
    /// Equipment injects heat into the fluid loop (e.g. boiler, heat pump in
    /// heating mode).
    #[default]
    Source,
    /// Equipment extracts heat from the fluid loop (e.g. distribution coil,
    /// radiant floor, cooling coil).
    Sink,
}

/// Per-step equipment contribution into a typed simulation port.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PortContribution {
    Thermal {
        zone: ZoneId,
        /// Convective sensible gain (W): goes directly to zone air.
        sensible_gain_w: f64,
        /// Radiant sensible gain (W): distributed to surface nodes via TMULT.
        /// sensible_gain_w + radiant_gain_w = total sensible gain.
        radiant_gain_w: f64,
        latent_gain_w: f64,
        category: ThermalCategory,
    },
    /// Short-wave (visible) radiation into a zone, absorbed by its interior
    /// surfaces as transmitted diffuse solar is (EnergyPlus adds the lights'
    /// visible gain to the zone's diffuse short-wave before distributing it).
    /// An internal gain.
    ShortWave { zone: ZoneId, shortwave_gain_w: f64 },
    Electrical {
        active_power_w: f64,
        reactive_power_var: f64,
        /// The bus this contribution belongs to. Defaults to
        /// [`BusId::MAIN`] so a contribution that names no bus lands on the
        /// utility service bus.
        #[serde(default)]
        bus_id: BusId,
        /// Active power the step could not serve because the bus changed
        /// state mid-step (W, `>= 0.0`). Excluded from `net_active_w`; the
        /// electrical solver books it as unserved energy. Zero on every
        /// step but an `Immediate` transfer transition.
        #[serde(default)]
        switchover_unserved_w: f64,
    },
    Fuel {
        fuel_type: FuelType,
        consumption_w: f64,
    },
    Fluid {
        loop_id: LoopId,
        flow_rate_kg_s: f64,
        supply_temp_c: f64,
        return_temp_c: f64,
        fluid_type: FluidType,
        /// Declared thermal power delivered to this loop (W).
        /// None when the contributor does not quantify thermal energy
        /// (e.g. static temperature/flow, or no thermal recovery active).
        thermal_power_w: Option<f64>,
        /// Hydraulic node within the loop topology.
        /// `FluidNodeId(0)` is the default serial node.
        node_id: FluidNodeId,
        /// Whether this equipment is a heat source (injecting heat) or a
        /// heat sink (extracting heat). Used to correctly sign the power
        /// contribution when computing `net_power_w`.
        direction: HeatTransferDirection,
    },
    Custom {
        domain_id: DomainId,
        payload: [f64; CUSTOM_PAYLOAD_LEN],
    },
    Humidity {
        zone: ZoneId,
        moisture_mass_flow_kg_s: f64,
        /// Thermal latent power `[W]` the same contributor already reported on
        /// its thermal port for this moisture flow, or `0.0` for a
        /// direct-only humidity source.
        #[serde(default)]
        paired_latent_gain_w: f64,
    },
}

/// Port kind tag used for init-time wiring validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortType {
    Thermal,
    Electrical,
    Fuel,
    Fluid,
    Custom,
    Humidity,
}

/// Port declaration used to pre-size and validate port slot wiring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortDeclaration {
    pub port_type: PortType,
    pub zone: Option<ZoneId>,
    pub loop_id: Option<LoopId>,
    pub domain_id: Option<DomainId>,
    pub fluid_type: Option<FluidType>,
    /// When present, declares this fluid port for a specific hydraulic
    /// node within the loop topology. `None` defaults to `FluidNodeId(0)`
    /// (serial loop). Set when contributing to a parallel-branch node.
    pub fluid_node_id: Option<FluidNodeId>,
    /// The electrical bus an `Electrical` port belongs to. `None` and
    /// `Some(BusId::MAIN)` both mean the main utility service bus; a
    /// non-main id places the equipment behind that sub-bus. Inert for
    /// non-electrical ports.
    #[serde(default)]
    pub electrical_bus_id: Option<BusId>,
}

impl PortDeclaration {
    pub const fn electrical() -> Self {
        Self {
            port_type: PortType::Electrical,
            zone: None,
            loop_id: None,
            domain_id: None,
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }

    /// Declares an electrical port on a specific bus. [`BusId::MAIN`]
    /// normalizes to `None`, so the declaration equals
    /// [`Self::electrical`] exactly.
    pub const fn electrical_on_bus(bus_id: BusId) -> Self {
        Self {
            port_type: PortType::Electrical,
            zone: None,
            loop_id: None,
            domain_id: None,
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: if bus_id.is_main() { None } else { Some(bus_id) },
        }
    }

    pub const fn thermal(zone: ZoneId) -> Self {
        Self {
            port_type: PortType::Thermal,
            zone: Some(zone),
            loop_id: None,
            domain_id: None,
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }

    pub const fn fuel() -> Self {
        Self {
            port_type: PortType::Fuel,
            zone: None,
            loop_id: None,
            domain_id: None,
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }

    pub fn fluid(loop_id: LoopId, fluid_type: FluidType) -> Self {
        Self {
            port_type: PortType::Fluid,
            zone: None,
            loop_id: Some(loop_id),
            domain_id: None,
            fluid_type: Some(fluid_type),
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }

    /// Declares a fluid port for a specific hydraulic node within the loop
    /// topology. Use for parallel-branch equipment that needs per-node flow
    /// resolution.
    pub fn fluid_with_node(loop_id: LoopId, fluid_type: FluidType, node_id: FluidNodeId) -> Self {
        Self {
            port_type: PortType::Fluid,
            zone: None,
            loop_id: Some(loop_id),
            domain_id: None,
            fluid_type: Some(fluid_type),
            fluid_node_id: Some(node_id),
            electrical_bus_id: None,
        }
    }

    pub fn custom(domain_id: DomainId) -> Self {
        Self {
            port_type: PortType::Custom,
            zone: None,
            loop_id: None,
            domain_id: Some(domain_id),
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }

    pub const fn humidity(zone: ZoneId) -> Self {
        Self {
            port_type: PortType::Humidity,
            zone: Some(zone),
            loop_id: None,
            domain_id: None,
            fluid_type: None,
            fluid_node_id: None,
            electrical_bus_id: None,
        }
    }
}

/// Thermal contribution totals for one zone.
///
/// `sensible_gain_w` is the **convective** sensible total (goes directly to zone
/// air); it is *not* the total sensible gain. Total sensible = sensible_gain_w +
/// radiant_gain_w. `latent_gain_w` is the zone total (sum across all categories).
/// `sensible_by_category`, `radiant_by_category`, and `latent_by_category` hold
/// per-category subtotals indexed by `ThermalCategory::index()`. Invariants:
/// `sum(sensible_by_category) == sensible_gain_w` (convective-only total);
/// `sum(latent_by_category) == latent_gain_w`.
/// `sensible_by_category[HvacCooling]` includes the fan heat offset — the
/// positive fan waste heat is folded into the negative coil cooling. For
/// coil-only cooling output (without fan heat), use equipment telemetry
/// fields `coil_sensible_cooling_w` and `coil_latent_cooling_w`.
/// Use fixed-size arrays to avoid HashMap allocation in the hot timestep loop.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThermalAccumulator {
    pub zone: ZoneId,
    pub sensible_gain_w: f64,
    pub radiant_gain_w: f64,
    pub latent_gain_w: f64,
    /// Short-wave (visible) internal gain (W), distributed to the zone's
    /// interior surfaces like transmitted diffuse solar.
    pub shortwave_gain_w: f64,
    pub sensible_by_category: [f64; THERMAL_CATEGORY_COUNT],
    pub radiant_by_category: [f64; THERMAL_CATEGORY_COUNT],
    pub latent_by_category: [f64; THERMAL_CATEGORY_COUNT],
}

/// A zone's heat from equipment, by the path it takes into the zone:
/// convective to the air, long-wave radiant and short-wave (visible) to the
/// surfaces, and latent to the air's moisture. Every consumer of zone gains
/// reads them through this one view so none of the heat is left out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ZoneHeat {
    pub convective_w: f64,
    pub radiant_w: f64,
    pub shortwave_w: f64,
    pub latent_w: f64,
}

impl ZoneHeat {
    /// The sensible part: convective, radiant and short-wave.
    pub fn sensible_w(&self) -> f64 {
        self.convective_w + self.radiant_w + self.shortwave_w
    }

    /// Sensible and latent together.
    pub fn total_w(&self) -> f64 {
        self.sensible_w() + self.latent_w
    }

    /// The heat added between `before` and `self`, path by path.
    pub fn since(&self, before: &Self) -> Self {
        Self {
            convective_w: self.convective_w - before.convective_w,
            radiant_w: self.radiant_w - before.radiant_w,
            shortwave_w: self.shortwave_w - before.shortwave_w,
            latent_w: self.latent_w - before.latent_w,
        }
    }

    /// Whether any path carries more than `threshold_w` in magnitude.
    pub fn exceeds(&self, threshold_w: f64) -> bool {
        [
            self.convective_w,
            self.radiant_w,
            self.shortwave_w,
            self.latent_w,
        ]
        .iter()
        .any(|w| w.abs() > threshold_w)
    }
}

impl ThermalAccumulator {
    pub fn new(zone: ZoneId) -> Self {
        Self {
            zone,
            sensible_gain_w: 0.0,
            radiant_gain_w: 0.0,
            latent_gain_w: 0.0,
            shortwave_gain_w: 0.0,
            sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            radiant_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
        }
    }

    /// The zone's heat from equipment this step, by path.
    pub fn heat(&self) -> ZoneHeat {
        ZoneHeat {
            convective_w: self.sensible_gain_w,
            radiant_w: self.radiant_gain_w,
            shortwave_w: self.shortwave_gain_w,
            latent_w: self.latent_gain_w,
        }
    }

    /// Every watt this step put into the zone: convective, long-wave
    /// radiant, short-wave and latent.
    pub fn total_gain_w(&self) -> f64 {
        self.heat().total_w()
    }

    pub fn add(
        &mut self,
        sensible_gain_w: f64,
        radiant_gain_w: f64,
        latent_gain_w: f64,
        category: ThermalCategory,
    ) {
        self.sensible_gain_w += sensible_gain_w;
        self.radiant_gain_w += radiant_gain_w;
        self.latent_gain_w += latent_gain_w;
        self.sensible_by_category[category.index()] += sensible_gain_w;
        self.radiant_by_category[category.index()] += radiant_gain_w;
        self.latent_by_category[category.index()] += latent_gain_w;
    }

    pub fn zero(&mut self) {
        self.sensible_gain_w = 0.0;
        self.radiant_gain_w = 0.0;
        self.latent_gain_w = 0.0;
        self.shortwave_gain_w = 0.0;
        self.sensible_by_category = [0.0; THERMAL_CATEGORY_COUNT];
        self.radiant_by_category = [0.0; THERMAL_CATEGORY_COUNT];
        self.latent_by_category = [0.0; THERMAL_CATEGORY_COUNT];
    }

    /// Sensible gain total for a specific category.
    pub fn sensible_for_category(&self, cat: ThermalCategory) -> f64 {
        self.sensible_by_category[cat.index()]
    }

    /// Radiant gain total for a specific category.
    pub fn radiant_for_category(&self, cat: ThermalCategory) -> f64 {
        self.radiant_by_category[cat.index()]
    }

    /// Latent gain total for a specific category.
    pub fn latent_for_category(&self, cat: ThermalCategory) -> f64 {
        self.latent_by_category[cat.index()]
    }
}

/// Electrical contribution totals on one bus.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ElectricalAccumulator {
    pub reactive_power_var: f64,
    pub load_power_w: f64,
    pub generation_power_w: f64,
    /// Active power the step could not serve because the bus changed state
    /// mid-step (W, `>= 0.0`). Excluded from [`Self::net_active_w`]: it is
    /// energy the loads did not consume, booked separately as unserved
    /// energy by the electrical solver. Zero on every step but an
    /// `Immediate` transfer transition.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub switchover_unserved_w: f64,
    /// Total count of electrical contributions accumulated this timestep.
    /// Gated on `observe` so zero overhead in production builds. The
    /// hares-core observer layer reads this counter and cross-references it
    /// with equipment EndUse to identify mis-signed generation contributions.
    #[cfg(feature = "observe")]
    #[serde(skip)]
    pub electrical_contribution_count: usize,
}

/// Serde `skip_serializing_if` predicate for an exactly-zero `f64`.
fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

impl ElectricalAccumulator {
    /// Net active power (W): load (positive) + generation (negative).
    /// Excludes [`Self::switchover_unserved_w`], which is unserved energy,
    /// not a contribution to the bus balance.
    pub fn net_active_w(&self) -> f64 {
        self.load_power_w + self.generation_power_w
    }

    /// Fold `other`'s totals into `self`, field by field. Used to sum a
    /// dwelling's buses into one premise total.
    pub fn add_assign(&mut self, other: &Self) {
        self.reactive_power_var += other.reactive_power_var;
        self.load_power_w += other.load_power_w;
        self.generation_power_w += other.generation_power_w;
        self.switchover_unserved_w += other.switchover_unserved_w;
        #[cfg(feature = "observe")]
        {
            self.electrical_contribution_count += other.electrical_contribution_count;
        }
    }

    pub fn zero(&mut self) {
        *self = Self::default();
    }
}

/// Electrical accumulation for one non-main bus: the bus identity beside
/// the accumulator its contributions land in.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct BusElectricalAccumulator {
    pub bus_id: BusId,
    pub electrical: ElectricalAccumulator,
}

impl BusElectricalAccumulator {
    pub fn new(bus_id: BusId) -> Self {
        Self {
            bus_id,
            electrical: ElectricalAccumulator::default(),
        }
    }

    pub fn zero(&mut self) {
        self.electrical.zero();
    }
}

/// Number of fuel types excluding `FuelType::None`.
pub const FUEL_TYPE_COUNT: usize = 7;

/// All fuel types in their canonical ordinal order (index 0..FUEL_TYPE_COUNT).
/// Use this as the single source of truth for iterating all real fuel types.
pub const ALL_FUEL_TYPES: [FuelType; FUEL_TYPE_COUNT] = [
    FuelType::Electric,
    FuelType::Gas,
    FuelType::Propane,
    FuelType::Oil,
    FuelType::Wood,
    FuelType::Coal,
    FuelType::WoodPellet,
];

/// Maps a `FuelType` to its array index in `FuelAccumulator::totals`.
/// `FuelType::None` returns `None`.
pub fn fuel_index(fuel_type: FuelType) -> Option<usize> {
    match fuel_type {
        FuelType::Electric => Some(0),
        FuelType::Gas => Some(1),
        FuelType::Propane => Some(2),
        FuelType::Oil => Some(3),
        FuelType::Wood => Some(4),
        FuelType::Coal => Some(5),
        FuelType::WoodPellet => Some(6),
        FuelType::None => None,
    }
}

/// Reverse lookup: maps a `FuelAccumulator` index (0..FUEL_TYPE_COUNT) back
/// to the corresponding `FuelType`. Returns `None` for out-of-range indices.
pub fn fuel_index_reverse(idx: usize) -> Option<FuelType> {
    match idx {
        0 => Some(FuelType::Electric),
        1 => Some(FuelType::Gas),
        2 => Some(FuelType::Propane),
        3 => Some(FuelType::Oil),
        4 => Some(FuelType::Wood),
        5 => Some(FuelType::Coal),
        6 => Some(FuelType::WoodPellet),
        _ => None,
    }
}

/// Fuel consumption totals grouped by fuel type.
///
/// Indexed by fuel type ordinal: [Electric=0, Gas=1, Propane=2, Oil=3,
/// Wood=4, Coal=5, WoodPellet=6].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct FuelAccumulator {
    totals: [f64; FUEL_TYPE_COUNT],
}

impl FuelAccumulator {
    pub fn zero(&mut self) {
        self.totals = [0.0; FUEL_TYPE_COUNT];
    }

    pub fn add(&mut self, fuel_type: FuelType, consumption_w: f64) -> Result<(), HaresError> {
        match fuel_index(fuel_type) {
            Some(idx) => {
                self.totals[idx] += consumption_w;
                Ok(())
            }
            None => Err(HaresError::Equipment(
                "FuelType::None should not write fuel port contributions".to_string(),
            )),
        }
    }

    pub fn get(&self, fuel_type: FuelType) -> f64 {
        fuel_index(fuel_type).map_or(0.0, |idx| self.totals[idx])
    }
}

/// Fluid contribution totals for one loop, fluid type, and hydraulic node.
///
/// The `node_id` identifies this accumulator's position in the loop topology.
/// When no explicit topology is configured, `FluidNodeId(0)` is the implied
/// default serial node for the entire loop.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FluidAccumulator {
    pub loop_id: LoopId,
    pub fluid_type: FluidType,
    /// Hydraulic node this accumulator represents within the loop topology.
    pub node_id: FluidNodeId,
    pub total_flow_kg_s: f64,
    pub mean_supply_temp_c: f64,
    pub mean_return_temp_c: f64,
    /// Sum of declared `thermal_power_w` values from all fluid contributions
    /// targeting this loop. None-aware: when a contributor sets
    /// `thermal_power_w = None` that contribution contributes zero here.
    pub total_thermal_power_w: f64,
    /// Whether the equipment writing to this accumulator is a heat source
    /// (injecting heat into the fluid) or a heat sink (extracting heat).
    /// `None` when the accumulator was created from a declaration and has
    /// not yet received a contribution; set to `Some(direction)` on the
    /// first call to [`add`](Self::add).
    pub direction: Option<HeatTransferDirection>,
}

impl FluidAccumulator {
    /// Creates a new accumulator for the default serial node (`FluidNodeId(0)`).
    pub fn new(loop_id: LoopId, fluid_type: FluidType) -> Self {
        Self {
            loop_id,
            fluid_type,
            node_id: FluidNodeId(0),
            total_flow_kg_s: 0.0,
            mean_supply_temp_c: 0.0,
            mean_return_temp_c: 0.0,
            total_thermal_power_w: 0.0,
            direction: None,
        }
    }

    /// Creates a new accumulator for a specific hydraulic node.
    pub fn with_node(loop_id: LoopId, fluid_type: FluidType, node_id: FluidNodeId) -> Self {
        Self {
            loop_id,
            fluid_type,
            node_id,
            total_flow_kg_s: 0.0,
            mean_supply_temp_c: 0.0,
            mean_return_temp_c: 0.0,
            total_thermal_power_w: 0.0,
            direction: None,
        }
    }

    pub fn add(
        &mut self,
        flow_rate_kg_s: f64,
        supply_temp_c: f64,
        return_temp_c: f64,
        thermal_power_w: Option<f64>,
        direction: HeatTransferDirection,
    ) -> Result<(), HaresError> {
        if flow_rate_kg_s < 0.0 {
            return Err(HaresError::Equipment("negative flow rate".to_string()));
        }
        // When the accumulator was created from a declaration without direction
        // info, the first contribution sets the direction. Subsequent
        // contributions must match (same node = same equipment = same role).
        if let Some(existing) = self.direction
            && existing != direction
        {
            return Err(HaresError::Equipment(format!(
                "direction mismatch on fluid accumulator {:?}/{:?}/{:?}: \
                     got {direction:?}, expected {existing:?}",
                self.loop_id, self.fluid_type, self.node_id
            )));
        }
        if self.direction.is_none() {
            self.direction = Some(direction);
        }
        const MIN_FLOW_KG_S: f64 = 1e-9;
        let new_total_flow = self.total_flow_kg_s + flow_rate_kg_s;
        if new_total_flow.abs() > MIN_FLOW_KG_S {
            self.mean_supply_temp_c = ((self.mean_supply_temp_c * self.total_flow_kg_s)
                + (supply_temp_c * flow_rate_kg_s))
                / new_total_flow;
            self.mean_return_temp_c = ((self.mean_return_temp_c * self.total_flow_kg_s)
                + (return_temp_c * flow_rate_kg_s))
                / new_total_flow;
        }
        self.total_flow_kg_s = new_total_flow;
        if let Some(tpw) = thermal_power_w {
            self.total_thermal_power_w += tpw;
        }
        Ok(())
    }

    pub fn zero(&mut self) {
        self.total_flow_kg_s = 0.0;
        self.mean_supply_temp_c = 0.0;
        self.mean_return_temp_c = 0.0;
        self.total_thermal_power_w = 0.0;
    }
}

/// Summed custom payload for one registered domain.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomAccumulator {
    pub domain_id: DomainId,
    pub payload: [f64; CUSTOM_PAYLOAD_LEN],
}

impl CustomAccumulator {
    pub fn new(domain_id: DomainId) -> Self {
        Self {
            domain_id,
            payload: [0.0; CUSTOM_PAYLOAD_LEN],
        }
    }

    pub fn add(&mut self, payload: [f64; CUSTOM_PAYLOAD_LEN]) {
        for (total, value) in self.payload.iter_mut().zip(payload) {
            *total += value;
        }
    }

    pub fn zero(&mut self) {
        self.payload = [0.0; CUSTOM_PAYLOAD_LEN];
    }
}

/// Humidity contribution totals for one zone.
///
/// Accumulates `moisture_mass_flow_kg_s` from equipment that explicitly
/// reports moisture removal/addition as a mass-flow rate (kg/s), bypassing
/// the latent-energy→humidity-ratio conversion that depends on a consistent
/// h_fg constant across all participants.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HumidityAccumulator {
    pub zone: ZoneId,
    pub moisture_mass_flow_kg_s: f64,
    /// Thermal latent power `[W]` already reported on the thermal port for
    /// the same contributor's moisture flow; `0.0` for direct-only humidity
    /// sources.
    #[serde(default)]
    pub paired_latent_gain_w: f64,
}

impl HumidityAccumulator {
    pub fn new(zone: ZoneId) -> Self {
        Self {
            zone,
            moisture_mass_flow_kg_s: 0.0,
            paired_latent_gain_w: 0.0,
        }
    }

    pub fn add(&mut self, moisture_mass_flow_kg_s: f64) {
        self.add_paired(moisture_mass_flow_kg_s, 0.0);
    }

    pub fn add_paired(&mut self, moisture_mass_flow_kg_s: f64, paired_latent_gain_w: f64) {
        self.moisture_mass_flow_kg_s += moisture_mass_flow_kg_s;
        self.paired_latent_gain_w += paired_latent_gain_w;
    }

    pub fn zero(&mut self) {
        self.moisture_mass_flow_kg_s = 0.0;
        self.paired_latent_gain_w = 0.0;
    }
}

/// Preallocated per-timestep accumulation slots.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct PortSlots {
    pub thermal: Vec<ThermalAccumulator>,
    /// Main utility service bus ([`BusId::MAIN`]) electrical accumulation,
    /// kept inline so single-bus dwellings never touch a `Vec`.
    pub electrical: ElectricalAccumulator,
    /// Non-main bus electrical accumulators, sorted ascending by
    /// [`BusId`], pre-allocated once in [`PortSlots::from_declarations`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub electrical_sub_buses: Vec<BusElectricalAccumulator>,
    pub fuel: FuelAccumulator,
    pub fluid: Vec<FluidAccumulator>,
    pub custom: Vec<CustomAccumulator>,
    pub humidity: Vec<HumidityAccumulator>,
}

bitflags! {
    /// Packed port-class bitmask of a resolved [`PortSlotScope`].
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct PortScopeClasses: u16 {
        /// One or more thermal accumulator slots are in scope.
        const THERMAL = 1 << 0;
        /// The main electrical bus accumulator ([`PortSlots::electrical`]) is
        /// in scope.
        const ELECTRICAL_MAIN = 1 << 1;
        /// One or more non-main electrical sub-bus accumulators are in scope.
        const ELECTRICAL_SUB_BUS = 1 << 2;
        /// The shared fuel accumulator ([`PortSlots::fuel`]) is in scope.
        const FUEL = 1 << 3;
        /// One or more fluid accumulators are in scope.
        const FLUID = 1 << 4;
        /// One or more custom-domain accumulators are in scope.
        const CUSTOM = 1 << 5;
        /// One or more humidity accumulators are in scope.
        const HUMIDITY = 1 << 6;
    }
}

/// One equipment's declared-port scope within a live [`PortSlots`] layout.
///
/// Derived once from the equipment's port declarations, core capabilities,
/// end use, and zone bindings against the live layout. The packed
/// [`PortScopeClasses`] bitmask answers class membership directly while the
/// index vectors pin the exact slots of each multi-slot class in live table
/// order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortSlotScope {
    classes: PortScopeClasses,
    thermal: Vec<usize>,
    electrical_sub_buses: Vec<usize>,
    fluid: Vec<usize>,
    custom: Vec<usize>,
    humidity: Vec<usize>,
}

impl PortSlotScope {
    /// Resolves `declarations` against `layout`, with the capability and
    /// zone-binding fallbacks that keep declared capabilities from diverging
    /// from declared ports:
    ///
    /// - `CoreCapabilities::ELECTRIC` or `REACTIVE` with no explicit
    ///   `Electrical` declaration includes the main electrical accumulator;
    /// - `CoreCapabilities::FUEL` includes the fuel accumulator;
    /// - HVAC heating/cooling equipment includes every zone in `bound_zones`
    ///   (its `zone_bindings()`) in its thermal scope.
    ///
    /// Returns `None` when a declaration is missing a required identifier
    /// (zone for thermal or humidity, loop id or fluid type for fluid, domain
    /// id for custom), when a malformed declaration cannot be resolved to a
    /// specific slot, or when a declared slot is absent from `layout`
    /// (including a bound HVAC zone's thermal slot). Callers treat `None` as
    /// a full-table fallback so an unrecognized layout can never narrow the
    /// write boundary silently.
    #[must_use]
    pub fn resolve(
        layout: &PortSlots,
        declarations: &[PortDeclaration],
        capabilities: CoreCapabilities,
        end_use: &EndUse,
        bound_zones: &[ZoneId],
    ) -> Option<Self> {
        let mut scope = Self::default();
        let mut has_electrical_declaration = false;

        for decl in declarations {
            match decl.port_type {
                PortType::Thermal => {
                    let zone = decl.zone?;
                    let index = layout.thermal.iter().position(|acc| acc.zone == zone)?;
                    scope.thermal.push(index);
                    scope.classes |= PortScopeClasses::THERMAL;
                }
                PortType::Humidity => {
                    let zone = decl.zone?;
                    let index = layout.humidity.iter().position(|acc| acc.zone == zone)?;
                    scope.humidity.push(index);
                    scope.classes |= PortScopeClasses::HUMIDITY;
                }
                PortType::Fluid => {
                    let (Some(loop_id), Some(fluid_type)) = (decl.loop_id, decl.fluid_type) else {
                        // A malformed fluid declaration names no specific slot,
                        // so the scope cannot be narrowed safely.
                        return None;
                    };
                    let node_id = decl.fluid_node_id.unwrap_or(FluidNodeId(0));
                    let index = layout.fluid.iter().position(|acc| {
                        acc.loop_id == loop_id
                            && acc.fluid_type == fluid_type
                            && acc.node_id == node_id
                    })?;
                    scope.fluid.push(index);
                    scope.classes |= PortScopeClasses::FLUID;
                }
                PortType::Custom => {
                    let domain_id = decl.domain_id?;
                    let index = layout
                        .custom
                        .iter()
                        .position(|acc| acc.domain_id == domain_id)?;
                    scope.custom.push(index);
                    scope.classes |= PortScopeClasses::CUSTOM;
                }
                PortType::Electrical => {
                    has_electrical_declaration = true;
                    let bus_id = decl.electrical_bus_id.unwrap_or(BusId::MAIN);
                    if bus_id.is_main() {
                        scope.classes |= PortScopeClasses::ELECTRICAL_MAIN;
                    } else {
                        let index = layout
                            .electrical_sub_buses
                            .binary_search_by_key(&bus_id, |slot| slot.bus_id)
                            .ok()?;
                        scope.electrical_sub_buses.push(index);
                        scope.classes |= PortScopeClasses::ELECTRICAL_SUB_BUS;
                    }
                }
                PortType::Fuel => {
                    scope.classes |= PortScopeClasses::FUEL;
                }
            }
        }

        if capabilities.intersects(CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE)
            && !has_electrical_declaration
        {
            scope.classes |= PortScopeClasses::ELECTRICAL_MAIN;
        }
        if capabilities.contains(CoreCapabilities::FUEL) {
            scope.classes |= PortScopeClasses::FUEL;
        }
        if *end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING {
            for &zone in bound_zones {
                let index = layout.thermal.iter().position(|acc| acc.zone == zone)?;
                scope.thermal.push(index);
                scope.classes |= PortScopeClasses::THERMAL;
            }
        }

        for indices in [
            &mut scope.thermal,
            &mut scope.electrical_sub_buses,
            &mut scope.fluid,
            &mut scope.custom,
            &mut scope.humidity,
        ] {
            indices.sort_unstable();
            indices.dedup();
        }
        Some(scope)
    }

    /// The packed port-class bitmask of this scope.
    #[must_use]
    pub fn classes(&self) -> PortScopeClasses {
        self.classes
    }

    /// Live `PortSlots::thermal` indices in scope, unique and ascending.
    #[must_use]
    pub fn thermal_indices(&self) -> &[usize] {
        &self.thermal
    }

    /// Live `PortSlots::electrical_sub_buses` indices in scope, unique and
    /// ascending.
    #[must_use]
    pub fn electrical_sub_bus_indices(&self) -> &[usize] {
        &self.electrical_sub_buses
    }

    /// Live `PortSlots::fluid` indices in scope, unique and ascending.
    #[must_use]
    pub fn fluid_indices(&self) -> &[usize] {
        &self.fluid
    }

    /// Live `PortSlots::custom` indices in scope, unique and ascending.
    #[must_use]
    pub fn custom_indices(&self) -> &[usize] {
        &self.custom
    }

    /// Live `PortSlots::humidity` indices in scope, unique and ascending.
    #[must_use]
    pub fn humidity_indices(&self) -> &[usize] {
        &self.humidity
    }

    fn electrical_totals(&self, slots: &PortSlots) -> ElectricalAccumulator {
        let mut total = if self.classes.contains(PortScopeClasses::ELECTRICAL_MAIN) {
            slots.electrical
        } else {
            ElectricalAccumulator::default()
        };
        for &index in &self.electrical_sub_buses {
            total.add_assign(&slots.electrical_sub_buses[index].electrical);
        }
        total
    }
}

/// Discarded contribution totals over a [`PortSlotScope`], in the same
/// units and signs as the full-table rollback log.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PortDeltaTotals {
    pub thermal_w: f64,
    pub electrical_w: f64,
    /// Discarded reactive power in `var`, matching
    /// [`ElectricalAccumulator::reactive_power_var`].
    pub electrical_var: f64,
    pub fuel_w: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FluidSlotKey {
    loop_id: LoopId,
    fluid_type: FluidType,
    node_id: FluidNodeId,
}

/// The validated append-only extension of a live port-slot layout.
///
/// Returned by [`PortSlots::plan_extension`] and
/// [`PortSlots::extend_from_declarations`]. Applying the same extension to
/// every buffer that mirrors the port layout keeps their accumulator order
/// identical so [`PortSlots::copy_into`] performs no heap allocation on the
/// step path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortSlotExtension {
    thermal_zones: Vec<ZoneId>,
    humidity_zones: Vec<ZoneId>,
    fluid_slots: Vec<FluidSlotKey>,
    /// Fluid loops declared by this extension that were not already in the
    /// live loop-type map; merged into the solver's map on commit.
    new_fluid_loop_types: HashMap<LoopId, FluidType>,
}

impl PortSlotExtension {
    /// Appends the extension's zeroed accumulators to `slots`, preserving
    /// every existing accumulator in place. Existing slots are never
    /// overwritten; a slot already present is left untouched.
    pub fn apply_to(&self, slots: &mut PortSlots) {
        for &zone in &self.thermal_zones {
            if !slots.thermal.iter().any(|acc| acc.zone == zone) {
                slots.thermal.push(ThermalAccumulator::new(zone));
            }
        }
        for &zone in &self.humidity_zones {
            if !slots.humidity.iter().any(|acc| acc.zone == zone) {
                slots.humidity.push(HumidityAccumulator::new(zone));
            }
        }
        for slot in &self.fluid_slots {
            if !slots.fluid.iter().any(|acc| {
                acc.loop_id == slot.loop_id
                    && acc.fluid_type == slot.fluid_type
                    && acc.node_id == slot.node_id
            }) {
                slots.fluid.push(FluidAccumulator::with_node(
                    slot.loop_id,
                    slot.fluid_type,
                    slot.node_id,
                ));
            }
        }
    }

    /// Whether the extension adds no accumulators and no loop types.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.thermal_zones.is_empty()
            && self.humidity_zones.is_empty()
            && self.fluid_slots.is_empty()
            && self.new_fluid_loop_types.is_empty()
    }

    /// The live loop-type map extended with this extension's new loops.
    #[must_use]
    pub fn merged_loop_types(
        &self,
        live_loop_types: &HashMap<LoopId, FluidType>,
    ) -> HashMap<LoopId, FluidType> {
        let mut merged = live_loop_types.clone();
        merged.extend(
            self.new_fluid_loop_types
                .iter()
                .map(|(loop_id, fluid_type)| (*loop_id, *fluid_type)),
        );
        merged
    }
}

impl PortSlots {
    /// Build pre-sized PortSlots from port declarations.
    /// This is the canonical construction path -- ensures accumulators
    /// match declared ports and rejects undeclared contributions at runtime.
    pub fn from_declarations(decls: &[PortDeclaration]) -> Self {
        let mut thermal = Vec::new();
        let mut fluid = Vec::new();
        let mut custom = Vec::new();
        let mut humidity = Vec::new();
        let mut electrical_sub_buses: Vec<BusElectricalAccumulator> = Vec::new();

        for decl in decls {
            match decl.port_type {
                PortType::Thermal => {
                    if let Some(zone) = decl.zone
                        && !thermal.iter().any(|t: &ThermalAccumulator| t.zone == zone)
                    {
                        thermal.push(ThermalAccumulator::new(zone));
                    }
                }
                PortType::Fluid => {
                    if let (Some(loop_id), Some(fluid_type)) = (decl.loop_id, decl.fluid_type) {
                        let node_id = decl.fluid_node_id.unwrap_or(FluidNodeId(0));
                        if !fluid.iter().any(|f: &FluidAccumulator| {
                            f.loop_id == loop_id
                                && f.fluid_type == fluid_type
                                && f.node_id == node_id
                        }) {
                            fluid.push(FluidAccumulator::with_node(loop_id, fluid_type, node_id));
                        }
                    }
                }
                PortType::Custom => {
                    if let Some(domain_id) = decl.domain_id
                        && !custom
                            .iter()
                            .any(|c: &CustomAccumulator| c.domain_id == domain_id)
                    {
                        custom.push(CustomAccumulator::new(domain_id));
                    }
                }
                PortType::Humidity => {
                    if let Some(zone) = decl.zone
                        && !humidity
                            .iter()
                            .any(|h: &HumidityAccumulator| h.zone == zone)
                    {
                        humidity.push(HumidityAccumulator::new(zone));
                    }
                }
                // Electrical and Fuel are singletons; the main bus accumulator
                // is pre-initialized via Default. A non-main electrical
                // declaration adds one pre-sized sub-bus slot.
                PortType::Electrical => {
                    if let Some(bus_id) = decl.electrical_bus_id
                        && !bus_id.is_main()
                        && !electrical_sub_buses.iter().any(|s| s.bus_id == bus_id)
                    {
                        electrical_sub_buses.push(BusElectricalAccumulator::new(bus_id));
                    }
                }
                PortType::Fuel => {}
            }
        }
        electrical_sub_buses.sort_unstable_by_key(|s| s.bus_id);

        Self {
            thermal,
            electrical: ElectricalAccumulator::default(),
            electrical_sub_buses,
            fuel: FuelAccumulator::default(),
            fluid,
            custom,
            humidity,
        }
    }

    /// Plans the append-only extension a live port-slot table needs for
    /// `declarations`, without mutating the table.
    ///
    /// Once stepping has begun the port layout is the live step contract
    /// shared by equipment, solvers, and every parallel buffer (the
    /// accumulators are zeroed each step, so their values are not state to
    /// preserve). A roster change may only append slots for newly declared
    /// ports, never reorder, remove, or overwrite an existing slot. The
    /// allowlist is deliberately narrow:
    ///
    /// - `Thermal(zone)` and `Humidity(zone)` append when `zone` exists in
    ///   `known_zones`; a nonexistent zone fails closed.
    /// - `Fluid(loop_id, fluid_type, node_id)` appends when `loop_id` does
    ///   not conflict with `live_loop_types` or an accumulator already in
    ///   this table; the new loop types ride the returned extension for the
    ///   fluid solver to install.
    /// - `Electrical(BusId::MAIN)` and `Fuel` are singletons already present;
    ///   a non-main bus must already have a sub-bus accumulator.
    /// - `Custom(domain)` must already have a custom accumulator.
    ///
    /// The returned [`PortSlotExtension`] records the exact slots and new
    /// loop types to apply to every parallel copy of this layout (`ports`,
    /// `rollback_ports`, and the observe build's port snapshot buffer), so
    /// all three receive the identical extension.
    pub fn plan_extension(
        &self,
        declarations: &[PortDeclaration],
        known_zones: &HashSet<ZoneId>,
        live_loop_types: &HashMap<LoopId, FluidType>,
    ) -> Result<PortSlotExtension, HaresError> {
        let mut extension = PortSlotExtension::default();

        for decl in declarations {
            match decl.port_type {
                PortType::Electrical => {
                    let bus_id = decl.electrical_bus_id.unwrap_or(BusId::MAIN);
                    if !bus_id.is_main()
                        && !self
                            .electrical_sub_buses
                            .iter()
                            .any(|slot| slot.bus_id == bus_id)
                    {
                        return Err(Self::frozen_port_error(
                            decl,
                            "a non-main electrical bus must be declared before the first step",
                        ));
                    }
                }
                PortType::Fuel => {}
                PortType::Thermal => {
                    let Some(zone) = decl.zone else {
                        return Err(Self::missing_zone_error(decl));
                    };
                    if !known_zones.contains(&zone) {
                        return Err(Self::missing_zone_error(decl));
                    }
                    if !self.thermal.iter().any(|acc| acc.zone == zone)
                        && !extension.thermal_zones.contains(&zone)
                    {
                        extension.thermal_zones.push(zone);
                    }
                }
                PortType::Humidity => {
                    let Some(zone) = decl.zone else {
                        return Err(Self::missing_zone_error(decl));
                    };
                    if !known_zones.contains(&zone) {
                        return Err(Self::missing_zone_error(decl));
                    }
                    if !self.humidity.iter().any(|acc| acc.zone == zone)
                        && !extension.humidity_zones.contains(&zone)
                    {
                        extension.humidity_zones.push(zone);
                    }
                }
                PortType::Fluid => {
                    let (Some(loop_id), Some(fluid_type)) = (decl.loop_id, decl.fluid_type) else {
                        // A declaration without loop/type is inert, as in
                        // `from_declarations` and the pre-extension guard.
                        continue;
                    };
                    let live_type = live_loop_types.get(&loop_id).copied().or_else(|| {
                        self.fluid
                            .iter()
                            .find(|acc| acc.loop_id == loop_id)
                            .map(|acc| acc.fluid_type)
                    });
                    if let Some(existing) = live_type
                        && existing != fluid_type
                    {
                        return Err(HaresError::Equipment(format!(
                            "declares a Fluid port for loop {loop_id:?} with fluid type \
                             {fluid_type:?}, conflicting with the live loop type {existing:?}"
                        )));
                    }
                    if let Some(existing) = extension.new_fluid_loop_types.get(&loop_id).copied()
                        && existing != fluid_type
                    {
                        return Err(HaresError::Equipment(format!(
                            "declares a Fluid port for loop {loop_id:?} with fluid type \
                             {fluid_type:?}, conflicting with loop type {existing:?} \
                             declared in the same candidate roster"
                        )));
                    }
                    if !live_loop_types.contains_key(&loop_id) {
                        extension
                            .new_fluid_loop_types
                            .entry(loop_id)
                            .or_insert(fluid_type);
                    }
                    let node_id = decl.fluid_node_id.unwrap_or(FluidNodeId(0));
                    if !self.fluid.iter().any(|acc| {
                        acc.loop_id == loop_id
                            && acc.fluid_type == fluid_type
                            && acc.node_id == node_id
                    }) && !extension.fluid_slots.iter().any(|slot| {
                        slot.loop_id == loop_id
                            && slot.fluid_type == fluid_type
                            && slot.node_id == node_id
                    }) {
                        extension.fluid_slots.push(FluidSlotKey {
                            loop_id,
                            fluid_type,
                            node_id,
                        });
                    }
                }
                PortType::Custom => {
                    let already_present = decl.domain_id.is_some_and(|domain| {
                        self.custom.iter().any(|acc| acc.domain_id == domain)
                    });
                    if !already_present {
                        return Err(Self::frozen_port_error(
                            decl,
                            "a custom domain must be registered before the first step",
                        ));
                    }
                }
            }
        }

        Ok(extension)
    }

    /// Appends the missing accumulators declared by `declarations` to this
    /// table without reordering, removing, or overwriting existing ones.
    ///
    /// Returns the [`PortSlotExtension`] applied, so a caller maintaining
    /// parallel copies of the same layout can apply the identical extension
    /// to each. See [`Self::plan_extension`] for the allowlist and failure
    /// boundaries.
    pub fn extend_from_declarations(
        &mut self,
        declarations: &[PortDeclaration],
        known_zones: &HashSet<ZoneId>,
        live_loop_types: &HashMap<LoopId, FluidType>,
    ) -> Result<PortSlotExtension, HaresError> {
        let extension = self.plan_extension(declarations, known_zones, live_loop_types)?;
        extension.apply_to(self);
        Ok(extension)
    }

    fn missing_zone_error(decl: &PortDeclaration) -> HaresError {
        let zone = decl
            .zone
            .map_or_else(|| "None".to_string(), |zone| format!("{zone:?}"));
        HaresError::Equipment(format!(
            "declares a {:?} port for zone {zone} which does not exist in the \
             environment model",
            decl.port_type
        ))
    }

    fn frozen_port_error(decl: &PortDeclaration, detail: &str) -> HaresError {
        HaresError::Equipment(format!(
            "declares a {:?} port (zone={:?}, loop={:?}, domain={:?}, \
             electrical_bus={:?}) with no accumulator in the dwelling's \
             port-slot table, and this port class is frozen because stepping \
             has begun: {detail}",
            decl.port_type, decl.zone, decl.loop_id, decl.domain_id, decl.electrical_bus_id
        ))
    }

    /// Copy `source` into `self`, reusing existing allocations.
    ///
    /// Unlike `clone_into` from the `ToOwned` trait (or `self.clone()`),
    /// this method reuses the pre-allocated Vec capacities in `self`
    /// (via `Vec::clone_from`) and copies the scalar accumulators by value.
    /// When called on a `PortSlots` that was initialised from the same
    /// declarations as `source`, no heap allocation occurs — only
    /// element-wise copies whose cost is proportional to the number of
    /// declared accumulators.
    #[inline]
    pub fn copy_into(&mut self, source: &Self) {
        self.thermal.clone_from(&source.thermal);
        self.electrical = source.electrical;
        self.electrical_sub_buses
            .clone_from(&source.electrical_sub_buses);
        self.fuel = source.fuel;
        self.fluid.clone_from(&source.fluid);
        self.custom.clone_from(&source.custom);
        self.humidity.clone_from(&source.humidity);
    }

    /// Copies only the slots selected by `scope` from `source` into `self`,
    /// leaving every accumulator outside the scope untouched. Reuses the
    /// existing buffers (no allocation) and requires that `self` and `source`
    /// carry the same layout the scope was resolved against.
    #[inline]
    pub fn copy_scope_from(&mut self, source: &Self, scope: &PortSlotScope) {
        let classes = scope.classes;
        if classes.contains(PortScopeClasses::THERMAL) {
            for &index in &scope.thermal {
                self.thermal[index] = source.thermal[index];
            }
        }
        if classes.contains(PortScopeClasses::ELECTRICAL_MAIN) {
            self.electrical = source.electrical;
        }
        if classes.contains(PortScopeClasses::ELECTRICAL_SUB_BUS) {
            for &index in &scope.electrical_sub_buses {
                self.electrical_sub_buses[index] = source.electrical_sub_buses[index];
            }
        }
        if classes.contains(PortScopeClasses::FUEL) {
            self.fuel = source.fuel;
        }
        if classes.contains(PortScopeClasses::FLUID) {
            for &index in &scope.fluid {
                self.fluid[index] = source.fluid[index];
            }
        }
        if classes.contains(PortScopeClasses::CUSTOM) {
            for &index in &scope.custom {
                self.custom[index] = source.custom[index];
            }
        }
        if classes.contains(PortScopeClasses::HUMIDITY) {
            for &index in &scope.humidity {
                self.humidity[index] = source.humidity[index];
            }
        }
    }

    /// Restores the slots selected by `scope` from `snapshot` into `self`,
    /// leaving every accumulator outside the scope untouched. The rollback
    /// counterpart of [`Self::copy_scope_from`].
    #[inline]
    pub fn restore_scope_from(&mut self, snapshot: &Self, scope: &PortSlotScope) {
        self.copy_scope_from(snapshot, scope);
    }

    /// Discarded contribution totals over `scope`: what `self` carries beyond
    /// `restored` in the scoped slots. The scoped counterpart of the full-table
    /// rollback totals, summing thermal slots in live table order and the
    /// scoped electrical buses in [`Self::electrical_totals`] order so the
    /// floating-point association matches the full-table calculation when the
    /// scope spans the table. Like [`Self::copy_scope_from`] and
    /// [`Self::restore_scope_from`], `self` and `restored` must carry the same
    /// layout `scope` was resolved against.
    #[must_use]
    pub fn discarded_totals_scoped(
        &self,
        restored: &Self,
        scope: &PortSlotScope,
    ) -> PortDeltaTotals {
        let classes = scope.classes;
        let thermal_w = if classes.contains(PortScopeClasses::THERMAL) {
            let rolled_back: f64 = scope
                .thermal
                .iter()
                .map(|&index| self.thermal[index].total_gain_w())
                .sum();
            let restored_w: f64 = scope
                .thermal
                .iter()
                .map(|&index| restored.thermal[index].total_gain_w())
                .sum();
            rolled_back - restored_w
        } else {
            0.0
        };
        let (electrical_w, electrical_var) = if classes
            .intersects(PortScopeClasses::ELECTRICAL_MAIN | PortScopeClasses::ELECTRICAL_SUB_BUS)
        {
            let rolled_back = scope.electrical_totals(self);
            let restored_totals = scope.electrical_totals(restored);
            (
                rolled_back.net_active_w() - restored_totals.net_active_w(),
                rolled_back.reactive_power_var - restored_totals.reactive_power_var,
            )
        } else {
            (0.0, 0.0)
        };
        let fuel_w = if classes.contains(PortScopeClasses::FUEL) {
            let rolled_back: f64 = ALL_FUEL_TYPES
                .iter()
                .map(|&fuel_type| self.fuel.get(fuel_type))
                .sum();
            let restored_fuel: f64 = ALL_FUEL_TYPES
                .iter()
                .map(|&fuel_type| restored.fuel.get(fuel_type))
                .sum();
            rolled_back - restored_fuel
        } else {
            0.0
        };
        PortDeltaTotals {
            thermal_w,
            electrical_w,
            electrical_var,
            fuel_w,
        }
    }

    /// The dwelling's premise-wide electrical totals: [`Self::electrical`]
    /// returned directly on a single-bus dwelling (zero extra float ops, so
    /// the single-bus result is bit-identical), otherwise the main bus
    /// accumulator plus every sub-bus accumulator.
    #[must_use]
    pub fn electrical_totals(&self) -> ElectricalAccumulator {
        if self.electrical_sub_buses.is_empty() {
            return self.electrical;
        }
        let mut total = self.electrical;
        for sub in &self.electrical_sub_buses {
            total.add_assign(&sub.electrical);
        }
        total
    }

    /// The accumulator for one bus, `None` when the bus is not declared.
    /// The main bus is always present.
    #[must_use]
    pub fn electrical_on_bus(&self, bus_id: BusId) -> Option<&ElectricalAccumulator> {
        if bus_id.is_main() {
            return Some(&self.electrical);
        }
        self.electrical_sub_buses
            .binary_search_by_key(&bus_id, |s| s.bus_id)
            .ok()
            .map(|idx| &self.electrical_sub_buses[idx].electrical)
    }

    fn electrical_on_bus_mut(&mut self, bus_id: BusId) -> Option<&mut ElectricalAccumulator> {
        if bus_id.is_main() {
            return Some(&mut self.electrical);
        }
        let idx = self
            .electrical_sub_buses
            .binary_search_by_key(&bus_id, |s| s.bus_id)
            .ok()?;
        Some(&mut self.electrical_sub_buses[idx].electrical)
    }

    pub fn zero(&mut self) {
        for thermal in &mut self.thermal {
            thermal.zero();
        }
        self.electrical.zero();
        for sub in &mut self.electrical_sub_buses {
            sub.zero();
        }
        self.fuel.zero();
        for fluid in &mut self.fluid {
            fluid.zero();
        }
        for custom in &mut self.custom {
            custom.zero();
        }
        for humidity in &mut self.humidity {
            humidity.zero();
        }
    }

    pub fn accumulate(&mut self, contribution: &PortContribution) -> Result<(), HaresError> {
        match contribution {
            PortContribution::Thermal {
                zone,
                sensible_gain_w,
                radiant_gain_w,
                latent_gain_w,
                category,
            } => {
                if let Some(total) = self.thermal.iter_mut().find(|entry| entry.zone == *zone) {
                    total.add(*sensible_gain_w, *radiant_gain_w, *latent_gain_w, *category);
                } else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared thermal zone: {zone:?}"
                    )));
                }
            }
            PortContribution::ShortWave {
                zone,
                shortwave_gain_w,
            } => {
                let Some(total) = self.thermal.iter_mut().find(|entry| entry.zone == *zone) else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared thermal zone: {zone:?}"
                    )));
                };
                total.shortwave_gain_w += *shortwave_gain_w;
            }
            PortContribution::Electrical {
                active_power_w,
                reactive_power_var,
                bus_id,
                switchover_unserved_w,
            } => {
                // Defensive sign-convention validation: electrical power values
                // must be finite. Non-finite (NaN, ±∞) values indicate an
                // equipment bug upstream of the port boundary, so the write is
                // a typed error in every build profile.
                if !active_power_w.is_finite() || !reactive_power_var.is_finite() {
                    return Err(HaresError::Equipment(format!(
                        "non-finite electrical contribution: \
                         active_power_w={active_power_w}, \
                         reactive_power_var={reactive_power_var}"
                    )));
                }
                // The unserved sideband is unserved energy: a non-zero write
                // must be a finite, non-negative number of watts, else the
                // solver's energy accounts would silently go wrong.
                if *switchover_unserved_w != 0.0
                    && (!switchover_unserved_w.is_finite() || *switchover_unserved_w < 0.0)
                {
                    return Err(HaresError::Equipment(format!(
                        "invalid electrical switchover_unserved_w: {switchover_unserved_w} \
                         (must be finite and non-negative)"
                    )));
                }

                let Some(total) = self.electrical_on_bus_mut(*bus_id) else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared electrical bus: {bus_id} has no accumulator in the \
                         dwelling's port-slot table"
                    )));
                };
                total.reactive_power_var += reactive_power_var;
                total.switchover_unserved_w += switchover_unserved_w;
                if *active_power_w >= 0.0 {
                    total.load_power_w += active_power_w;
                } else {
                    total.generation_power_w += active_power_w;
                }

                // Invariant: accumulated load power must be non-negative, and
                // generation must be non-positive. A sign violation indicates a
                // contributor mis-classified its contribution (e.g. a generator
                // writing a positive value to the electrical port). Absolute
                // magnitude is not clamped: a single unrealistic accumulation
                // (e.g. a pathological COP→0 heat-pump test drawing GW-scale
                // electric power in one step) would be a false positive. The
                // guard exists to catch sign errors and the factor-1000 unit
                // regression pattern where a kW value silently enters the W port.
                if total.load_power_w < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "electrical load_power_w must be non-negative, got {}",
                        total.load_power_w
                    )));
                }
                if total.generation_power_w > 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "electrical generation_power_w must be non-positive, got {}",
                        total.generation_power_w
                    )));
                }

                #[cfg(feature = "observe")]
                {
                    total.electrical_contribution_count += 1;
                }
            }
            PortContribution::Fuel {
                fuel_type,
                consumption_w,
            } => {
                self.fuel.add(*fuel_type, *consumption_w)?;
            }
            PortContribution::Fluid {
                loop_id,
                flow_rate_kg_s,
                supply_temp_c,
                return_temp_c,
                fluid_type,
                thermal_power_w,
                node_id,
                direction,
            } => {
                if let Some(total) = self.fluid.iter_mut().find(|entry| {
                    entry.loop_id == *loop_id
                        && entry.fluid_type == *fluid_type
                        && entry.node_id == *node_id
                }) {
                    total.add(
                        *flow_rate_kg_s,
                        *supply_temp_c,
                        *return_temp_c,
                        *thermal_power_w,
                        *direction,
                    )?;
                } else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared fluid loop: {loop_id:?} with fluid type {fluid_type:?} and node {node_id:?}"
                    )));
                }
            }
            PortContribution::Custom { domain_id, payload } => {
                if let Some(total) = self
                    .custom
                    .iter_mut()
                    .find(|entry| entry.domain_id == *domain_id)
                {
                    total.add(*payload);
                } else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared custom domain: {domain_id:?}"
                    )));
                }
            }
            PortContribution::Humidity {
                zone,
                moisture_mass_flow_kg_s,
                paired_latent_gain_w,
            } => {
                if let Some(total) = self.humidity.iter_mut().find(|entry| entry.zone == *zone) {
                    total.add_paired(*moisture_mass_flow_kg_s, *paired_latent_gain_w);
                } else {
                    return Err(HaresError::Equipment(format!(
                        "undeclared humidity zone: {zone:?}"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Collect the distinct `(loop_id, fluid_type)` pairs declared by fluid
/// ports, in first-declaration order.
///
/// This is the fluid loop map's source of truth: every loop a fluid port
/// declares exists, with the type its declaring ports agree on. Declarations
/// without a loop id or fluid type are inert and skipped. Two pairs naming
/// one loop with different fluid types are both returned, for the fluid
/// solver's loop-type planning to reject.
pub fn fluid_loop_declarations(decls: &[PortDeclaration]) -> Vec<(LoopId, FluidType)> {
    let mut loops: Vec<(LoopId, FluidType)> = Vec::new();
    for decl in decls {
        if decl.port_type != PortType::Fluid {
            continue;
        }
        if let (Some(loop_id), Some(fluid_type)) = (decl.loop_id, decl.fluid_type)
            && !loops.contains(&(loop_id, fluid_type))
        {
            loops.push((loop_id, fluid_type));
        }
    }
    loops
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(left: f64, right: f64) {
        assert!((left - right).abs() < 1e-9, "left={left}, right={right}");
    }

    #[test]
    fn thermal_contributions_are_summed() {
        let zone = ZoneId(3);
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };

        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 100.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 20.0,
                category: ThermalCategory::InternalGain,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: -10.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 5.0,
                category: ThermalCategory::InternalGain,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 25.5,
                radiant_gain_w: 0.0,
                latent_gain_w: -2.5,
                category: ThermalCategory::InternalGain,
            })
            .unwrap();

        approx_eq(slots.thermal[0].sensible_gain_w, 115.5);
        approx_eq(slots.thermal[0].latent_gain_w, 22.5);
    }

    #[test]
    fn mixed_category_contributions_route_to_correct_slots() {
        let zone = ZoneId(1);
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };

        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 100.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::HvacHeating,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: -50.0,
                radiant_gain_w: 0.0,
                latent_gain_w: -10.0,
                category: ThermalCategory::HvacCooling,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 25.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 40.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 15.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::DuctLoss,
            })
            .unwrap();

        // Aggregate total is sum of all contributions.
        approx_eq(slots.thermal[0].sensible_gain_w, 130.0); // 100 - 50 + 25 + 40 + 15
        approx_eq(slots.thermal[0].latent_gain_w, -10.0);

        // Per-category subtotals.
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::HvacHeating),
            100.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::HvacCooling),
            -50.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::InternalGain),
            25.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::JacketLoss),
            40.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::DuctLoss),
            15.0,
        );
    }

    #[test]
    fn residual_ideal_hvac_is_the_last_category_and_routes_to_its_own_slot() {
        assert_eq!(
            ThermalCategory::ResidualIdealHvac.index(),
            THERMAL_CATEGORY_COUNT - 1,
            "the residual category must occupy the last per-category slot"
        );
        assert_eq!(THERMAL_CATEGORY_COUNT, 7);

        let zone = ZoneId(1);
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: -4200.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::ResidualIdealHvac,
            })
            .unwrap();

        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::ResidualIdealHvac),
            -4200.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::HvacCooling),
            0.0,
        );
    }

    #[test]
    fn zero_resets_all_accumulators() {
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 10.0,
                radiant_gain_w: 3.0,
                latent_gain_w: 5.0,
                shortwave_gain_w: 2.0,
                sensible_by_category: [1.0, 2.0, 3.0, 4.0, 0.0, 0.0, 0.0],
                radiant_by_category: [0.0, 0.0, 3.0, 0.0, 0.0, 0.0, 0.0],
                latent_by_category: [0.0, 0.0, 5.0, 0.0, 0.0, 0.0, 0.0],
            }],
            electrical: {
                ElectricalAccumulator {
                    reactive_power_var: 1.0,
                    load_power_w: 4.0,
                    ..Default::default()
                }
            },
            fuel: {
                let mut f = FuelAccumulator::default();
                f.add(FuelType::Electric, 1.0).unwrap();
                f.add(FuelType::Gas, 2.0).unwrap();
                f
            },
            fluid: vec![FluidAccumulator {
                loop_id: LoopId(9),
                fluid_type: FluidType::Water,
                node_id: FluidNodeId(0),
                total_flow_kg_s: 1.2,
                mean_supply_temp_c: 45.0,
                mean_return_temp_c: 40.0,
                total_thermal_power_w: 0.0,
                direction: None,
            }],
            custom: vec![CustomAccumulator {
                domain_id: DomainId(12),
                payload: [1.0; 16],
            }],
            humidity: vec![HumidityAccumulator {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: 0.001,
                paired_latent_gain_w: 0.0,
            }],
            electrical_sub_buses: Vec::new(),
        };

        slots.zero();

        approx_eq(slots.thermal[0].sensible_gain_w, 0.0);
        approx_eq(slots.thermal[0].shortwave_gain_w, 0.0);
        approx_eq(slots.thermal[0].radiant_gain_w, 0.0);
        approx_eq(slots.thermal[0].latent_gain_w, 0.0);
        assert_eq!(
            slots.thermal[0].sensible_by_category, [0.0; THERMAL_CATEGORY_COUNT],
            "zero() must clear per-category array"
        );
        assert_eq!(
            slots.thermal[0].radiant_by_category, [0.0; THERMAL_CATEGORY_COUNT],
            "zero() must clear radiant per-category array"
        );
        approx_eq(slots.electrical.reactive_power_var, 0.0);
        approx_eq(slots.electrical.load_power_w, 0.0);
        approx_eq(slots.electrical.generation_power_w, 0.0);
        approx_eq(slots.fuel.get(FuelType::Electric), 0.0);
        approx_eq(slots.fuel.get(FuelType::Gas), 0.0);
        approx_eq(slots.fluid[0].total_flow_kg_s, 0.0);
        approx_eq(slots.fluid[0].mean_supply_temp_c, 0.0);
        approx_eq(slots.fluid[0].mean_return_temp_c, 0.0);
        assert_eq!(slots.custom[0].payload, [0.0; 16]);
        approx_eq(slots.humidity[0].moisture_mass_flow_kg_s, 0.0);
    }

    #[test]
    fn ports_non_finite_write_is_an_error_in_release() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Electrical {
            active_power_w: f64::NAN,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        });
        assert!(
            result.is_err(),
            "a non-finite electrical write must be a typed error in every build profile"
        );
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 1500.0,
            reactive_power_var: f64::NAN,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        });
        assert!(
            result.is_err(),
            "a non-finite electrical write must be a typed error in every build profile"
        );
    }

    #[test]
    fn electrical_sign_violation_is_an_error_in_every_profile() {
        let mut slots = PortSlots::default();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: -500.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .expect("a negative write seeds the generation side");
        // A positive write onto the generation side is impossible via the sign
        // split; force the accumulator past the bound the way a mis-classified
        // contribution would and confirm the check fires.
        slots.electrical.generation_power_w = 10.0;
        let result = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 1.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        });
        assert!(
            result.is_err(),
            "a sign-violating accumulation must be a typed error in every build profile"
        );
    }

    #[test]
    fn fluid_accumulator_zero_resets_state() {
        let mut fluid = FluidAccumulator::new(LoopId(2), FluidType::Glycol);
        fluid
            .add(0.4, 50.0, 45.0, None, HeatTransferDirection::Source)
            .unwrap();
        fluid
            .add(0.6, 46.0, 41.0, None, HeatTransferDirection::Source)
            .unwrap();

        approx_eq(fluid.total_flow_kg_s, 1.0);
        approx_eq(fluid.mean_supply_temp_c, 47.6);
        approx_eq(fluid.mean_return_temp_c, 42.6);

        fluid.zero();
        approx_eq(fluid.total_flow_kg_s, 0.0);
        approx_eq(fluid.mean_supply_temp_c, 0.0);
        approx_eq(fluid.mean_return_temp_c, 0.0);
    }

    #[test]
    fn custom_accumulator_zero_resets_payload() {
        let mut custom = CustomAccumulator::new(DomainId(5));
        custom.add([1.0; 16]);
        custom.add([2.0; 16]);
        assert_eq!(custom.payload, [3.0; 16]);

        custom.zero();
        assert_eq!(custom.payload, [0.0; 16]);
    }

    #[test]
    fn fluid_and_custom_contributions_accumulate() {
        let mut slots = PortSlots {
            fluid: vec![FluidAccumulator::new(LoopId(7), FluidType::Water)],
            custom: vec![CustomAccumulator::new(DomainId(3))],
            ..Default::default()
        };

        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(7),
                flow_rate_kg_s: 1.0,
                supply_temp_c: 40.0,
                return_temp_c: 35.0,
                fluid_type: FluidType::Water,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(7),
                flow_rate_kg_s: 1.0,
                supply_temp_c: 50.0,
                return_temp_c: 45.0,
                fluid_type: FluidType::Water,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Custom {
                domain_id: DomainId(3),
                payload: [0.5; 16],
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Custom {
                domain_id: DomainId(3),
                payload: [1.5; 16],
            })
            .unwrap();

        assert_eq!(slots.fluid.len(), 1);
        assert_eq!(slots.custom.len(), 1);
        approx_eq(slots.fluid[0].total_flow_kg_s, 2.0);
        approx_eq(slots.fluid[0].mean_supply_temp_c, 45.0);
        approx_eq(slots.fluid[0].mean_return_temp_c, 40.0);
        assert_eq!(slots.custom[0].payload, [2.0; 16]);
    }

    #[test]
    fn fluid_accumulator_zero_flow_on_fresh() {
        let mut fluid = FluidAccumulator::new(LoopId(1), FluidType::Water);
        fluid
            .add(0.0, 50.0, 40.0, None, HeatTransferDirection::Source)
            .unwrap();
        approx_eq(fluid.total_flow_kg_s, 0.0);
        approx_eq(fluid.mean_supply_temp_c, 0.0);
        approx_eq(fluid.mean_return_temp_c, 0.0);
    }

    #[test]
    fn fuel_accumulator_tracks_all_fuel_types() {
        let mut fuel = FuelAccumulator::default();
        fuel.add(FuelType::Electric, 100.0).unwrap();
        fuel.add(FuelType::Gas, 200.0).unwrap();
        fuel.add(FuelType::Propane, 300.0).unwrap();
        fuel.add(FuelType::Oil, 400.0).unwrap();
        fuel.add(FuelType::Wood, 500.0).unwrap();
        fuel.add(FuelType::Coal, 600.0).unwrap();
        fuel.add(FuelType::WoodPellet, 700.0).unwrap();
        approx_eq(fuel.get(FuelType::Electric), 100.0);
        approx_eq(fuel.get(FuelType::Gas), 200.0);
        approx_eq(fuel.get(FuelType::Propane), 300.0);
        approx_eq(fuel.get(FuelType::Oil), 400.0);
        approx_eq(fuel.get(FuelType::Wood), 500.0);
        approx_eq(fuel.get(FuelType::Coal), 600.0);
        approx_eq(fuel.get(FuelType::WoodPellet), 700.0);
    }

    #[test]
    fn fuel_accumulator_rejects_none() {
        let mut fuel = FuelAccumulator::default();
        let result = fuel.add(FuelType::None, 500.0);
        assert!(result.is_err());
    }

    #[test]
    fn accumulate_to_undeclared_zone_returns_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Thermal {
            zone: ZoneId(99),
            sensible_gain_w: 50.0,
            radiant_gain_w: 0.0,
            latent_gain_w: 10.0,
            category: ThermalCategory::InternalGain,
        });
        assert!(result.is_err());
    }

    #[test]
    fn accumulate_to_undeclared_fluid_loop_returns_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Fluid {
            loop_id: LoopId(1),
            flow_rate_kg_s: 1.0,
            supply_temp_c: 40.0,
            return_temp_c: 35.0,
            fluid_type: FluidType::Water,
            thermal_power_w: None,
            node_id: FluidNodeId(0),
            direction: HeatTransferDirection::Source,
        });
        assert!(result.is_err());
    }

    #[test]
    fn accumulate_to_undeclared_custom_domain_returns_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Custom {
            domain_id: DomainId(3),
            payload: [0.5; 16],
        });
        assert!(result.is_err());
    }

    #[test]
    fn fuel_accumulator_zero_clears_all() {
        let mut fuel = FuelAccumulator::default();
        fuel.add(FuelType::Electric, 100.0).unwrap();
        fuel.add(FuelType::Gas, 200.0).unwrap();
        fuel.zero();
        approx_eq(fuel.get(FuelType::Electric), 0.0);
        approx_eq(fuel.get(FuelType::Gas), 0.0);
        approx_eq(fuel.get(FuelType::Propane), 0.0);
        approx_eq(fuel.get(FuelType::Oil), 0.0);
    }

    #[test]
    fn fluid_accumulate_separates_different_loops() {
        let mut slots = PortSlots {
            fluid: vec![
                FluidAccumulator::new(LoopId(1), FluidType::Water),
                FluidAccumulator::new(LoopId(2), FluidType::Glycol),
            ],
            ..Default::default()
        };
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(1),
                flow_rate_kg_s: 1.0,
                supply_temp_c: 40.0,
                return_temp_c: 35.0,
                fluid_type: FluidType::Water,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(2),
                flow_rate_kg_s: 2.0,
                supply_temp_c: 50.0,
                return_temp_c: 45.0,
                fluid_type: FluidType::Glycol,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        assert_eq!(slots.fluid.len(), 2);
        approx_eq(slots.fluid[0].total_flow_kg_s, 1.0);
        approx_eq(slots.fluid[1].total_flow_kg_s, 2.0);
    }

    /// Only fluid declarations name loops; identical pairs collapse, and a
    /// loop declared with two fluids yields both pairs for the loop-type
    /// planning to reject.
    #[test]
    fn fluid_loop_declarations_collect_distinct_fluid_pairs_in_order() {
        let thermal_carrying_a_loop = PortDeclaration {
            loop_id: Some(LoopId(3)),
            fluid_type: Some(FluidType::Water),
            ..PortDeclaration::thermal(ZoneId(1))
        };
        let decls = [
            thermal_carrying_a_loop,
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::electrical(),
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::fluid(LoopId(2), FluidType::Glycol),
            PortDeclaration::fluid(LoopId(1), FluidType::Glycol),
        ];
        assert_eq!(
            fluid_loop_declarations(&decls),
            vec![
                (LoopId(1), FluidType::Water),
                (LoopId(2), FluidType::Glycol),
                (LoopId(1), FluidType::Glycol),
            ]
        );
    }

    #[test]
    fn from_declarations_builds_correct_slots() {
        let decls = &[
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(2)),
            // Duplicate zone should be deduplicated
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::electrical(),
            PortDeclaration::custom(DomainId(5)),
            // Fluid port with loop_id and fluid_type should create accumulator
            PortDeclaration::fluid(LoopId(10), FluidType::Water),
            // Duplicate (loop_id, fluid_type) should be deduplicated
            PortDeclaration::fluid(LoopId(10), FluidType::Water),
        ];

        let slots = PortSlots::from_declarations(decls);
        assert_eq!(slots.thermal.len(), 2);
        assert_eq!(slots.thermal[0].zone, ZoneId(1));
        assert_eq!(slots.thermal[1].zone, ZoneId(2));
        assert_eq!(slots.custom.len(), 1);
        assert_eq!(slots.custom[0].domain_id, DomainId(5));
        // Fluid accumulator should be created from Fluid PortDeclaration
        assert_eq!(slots.fluid.len(), 1);
        assert_eq!(slots.fluid[0].loop_id, LoopId(10));
        assert_eq!(slots.fluid[0].fluid_type, FluidType::Water);

        // Verify accumulation works on the built slots
        let mut slots = slots;
        slots
            .accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: 100.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 10.0,
                category: ThermalCategory::HvacHeating,
            })
            .unwrap();
        approx_eq(slots.thermal[0].sensible_gain_w, 100.0);

        // Fluid accumulation should work
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(10),
                flow_rate_kg_s: 0.5,
                supply_temp_c: 50.0,
                return_temp_c: 30.0,
                fluid_type: FluidType::Water,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        approx_eq(slots.fluid[0].total_flow_kg_s, 0.5);

        // Undeclared zone should fail
        let err = slots.accumulate(&PortContribution::Thermal {
            zone: ZoneId(99),
            sensible_gain_w: 50.0,
            radiant_gain_w: 0.0,
            latent_gain_w: 5.0,
            category: ThermalCategory::InternalGain,
        });
        assert!(err.is_err());
    }

    #[test]
    fn fluid_accumulator_rejects_negative_flow() {
        let mut fluid = FluidAccumulator::new(LoopId(1), FluidType::Water);
        let result = fluid.add(-1.0, 50.0, 40.0, None, HeatTransferDirection::Source);
        assert!(result.is_err());
    }

    #[test]
    fn custom_port_factory_and_from_declarations() {
        let decls = &[
            PortDeclaration::custom(DomainId(7)),
            PortDeclaration::custom(DomainId(7)), // duplicate should be deduplicated
            PortDeclaration::custom(DomainId(8)),
        ];
        let slots = PortSlots::from_declarations(decls);
        assert_eq!(slots.custom.len(), 2);
        assert_eq!(slots.custom[0].domain_id, DomainId(7));
        assert_eq!(slots.custom[1].domain_id, DomainId(8));

        let mut slots = slots;
        slots
            .accumulate(&PortContribution::Custom {
                domain_id: DomainId(7),
                payload: [1.0; 16],
            })
            .unwrap();
        assert_eq!(slots.custom[0].payload, [1.0; 16]);
    }

    #[test]
    fn fuel_port_in_from_declarations() {
        let decls = &[
            PortDeclaration::fuel(),
            PortDeclaration::fuel(), // singletons -- no extra accumulators
        ];
        let mut slots = PortSlots::from_declarations(decls);
        slots
            .accumulate(&PortContribution::Fuel {
                fuel_type: FuelType::Gas,
                consumption_w: 500.0,
            })
            .unwrap();
        approx_eq(slots.fuel.get(FuelType::Gas), 500.0);
    }

    #[test]
    fn electrical_accumulator_tracks_load_and_generation_split() {
        let mut slots = PortSlots::default();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 3000.0,
                reactive_power_var: 0.4,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: -5000.0,
                reactive_power_var: -0.1,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        approx_eq(slots.electrical.net_active_w(), -2000.0);
        approx_eq(slots.electrical.reactive_power_var, 0.3);
        approx_eq(slots.electrical.load_power_w, 3000.0);
        approx_eq(slots.electrical.generation_power_w, -5000.0);
    }

    /// A single-bus dwelling keeps its electrical accumulator inline: the
    /// sub-bus vector stays empty and `electrical_totals` returns the main
    /// accumulator directly, so the single-bus premise total is bit-identical
    /// to the pre-sub-bus result.
    #[test]
    fn port_slots_single_bus_keeps_main_inline() {
        assert_eq!(
            PortDeclaration::electrical_on_bus(BusId::MAIN),
            PortDeclaration::electrical(),
            "an explicit MAIN declaration must normalize to the legacy declaration"
        );
        let mut slots = PortSlots::from_declarations(&[PortDeclaration::electrical()]);
        assert!(
            slots.electrical_sub_buses.is_empty(),
            "a MAIN-only declaration must not allocate a sub-bus slot"
        );
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 1200.0,
                reactive_power_var: 0.2,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        let totals = slots.electrical_totals();
        assert_eq!(
            totals, slots.electrical,
            "the single-bus total is the main bus"
        );
        assert!(slots.electrical_on_bus(BusId::MAIN).is_some());
        assert!(
            slots.electrical_on_bus(BusId(1)).is_none(),
            "an undeclared bus has no accumulator"
        );
    }

    /// Non-main declarations produce one sorted accumulator each, and
    /// contributions route to the bus they name; `electrical_totals` sums the
    /// main and sub-bus accumulators into the premise total.
    #[test]
    fn port_slots_sort_and_route_non_main_buses() {
        let mut slots = PortSlots::from_declarations(&[
            PortDeclaration::electrical(),
            PortDeclaration::electrical_on_bus(BusId(3)),
            PortDeclaration::electrical_on_bus(BusId(1)),
        ]);
        assert_eq!(
            slots
                .electrical_sub_buses
                .iter()
                .map(|s| s.bus_id)
                .collect::<Vec<_>>(),
            vec![BusId(1), BusId(3)],
            "sub-bus accumulators are sorted ascending by bus id"
        );
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 100.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 200.0,
                reactive_power_var: 0.0,
                bus_id: BusId(1),
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: -50.0,
                reactive_power_var: 0.0,
                bus_id: BusId(3),
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        approx_eq(slots.electrical.load_power_w, 100.0);
        approx_eq(
            slots.electrical_on_bus(BusId(1)).unwrap().load_power_w,
            200.0,
        );
        approx_eq(
            slots
                .electrical_on_bus(BusId(3))
                .unwrap()
                .generation_power_w,
            -50.0,
        );
        approx_eq(slots.electrical_totals().net_active_w(), 250.0);
    }

    /// `zero` and `copy_into` reset and refill the sub-bus vector in place,
    /// so a steady-state step reuses its capacity instead of reallocating.
    #[test]
    fn port_slots_zero_and_copy_into_preserve_sub_bus_capacity() {
        let declarations = [
            PortDeclaration::electrical(),
            PortDeclaration::electrical_on_bus(BusId(1)),
            PortDeclaration::electrical_on_bus(BusId(2)),
        ];
        let mut slots = PortSlots::from_declarations(&declarations);
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 125.0,
                reactive_power_var: 3.0,
                bus_id: BusId(2),
                switchover_unserved_w: 7.0,
            })
            .unwrap();
        let totals = slots.electrical_totals();
        assert_eq!(totals.net_active_w(), 125.0);
        assert_eq!(
            totals.switchover_unserved_w, 7.0,
            "premise totals carry the unserved sideband without adding it to net power"
        );

        let capacity = slots.electrical_sub_buses.capacity();
        assert!(capacity >= 2);
        slots.zero();
        assert_eq!(
            slots.electrical_sub_buses.capacity(),
            capacity,
            "zero must keep the sub-bus capacity"
        );
        assert!(
            slots
                .electrical_sub_buses
                .iter()
                .all(|slot| slot.electrical == ElectricalAccumulator::default()),
            "zero must clear every sub-bus value, not only MAIN"
        );

        let mut target = PortSlots::from_declarations(&declarations);
        target
            .accumulate(&PortContribution::Electrical {
                active_power_w: 900.0,
                reactive_power_var: -2.0,
                bus_id: BusId(1),
                switchover_unserved_w: 4.0,
            })
            .unwrap();
        let target_capacity = target.electrical_sub_buses.capacity();
        target.copy_into(&slots);
        assert_eq!(
            target.electrical_sub_buses.capacity(),
            target_capacity,
            "copy_into must keep the destination's sub-bus capacity"
        );
        assert_eq!(
            target, slots,
            "copy_into must replace stale sub-bus contents as well as the layout"
        );
    }

    /// A write to an undeclared non-main bus, or a non-finite/negative
    /// `switchover_unserved_w`, fails closed with `HaresError::Equipment`
    /// rather than silently dropping the contribution or corrupting the
    /// energy accounts.
    #[test]
    fn port_slots_fail_closed_on_undeclared_bus_and_invalid_unserved() {
        let mut slots = PortSlots::from_declarations(&[PortDeclaration::electrical()]);
        let undeclared = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 10.0,
            reactive_power_var: 0.0,
            bus_id: BusId(7),
            switchover_unserved_w: 0.0,
        });
        assert!(
            matches!(undeclared, Err(HaresError::Equipment(ref message)) if message.contains("undeclared electrical bus")),
            "an undeclared bus must fail closed, got {undeclared:?}"
        );
        let negative = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 10.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: -1.0,
        });
        assert!(
            matches!(negative, Err(HaresError::Equipment(ref message)) if message.contains("switchover_unserved_w")),
            "a negative unserved write must fail closed, got {negative:?}"
        );
        let nan = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 10.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: f64::NAN,
        });
        assert!(
            matches!(nan, Err(HaresError::Equipment(ref message)) if message.contains("switchover_unserved_w")),
            "a non-finite unserved write must fail closed, got {nan:?}"
        );
    }

    #[test]
    fn positive_active_power_routes_to_load() {
        let mut slots = PortSlots::default();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 3000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        approx_eq(slots.electrical.load_power_w, 3000.0);
        approx_eq(slots.electrical.generation_power_w, 0.0);
    }

    #[test]
    fn negative_active_power_routes_to_generation() {
        let mut slots = PortSlots::default();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: -5000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        approx_eq(slots.electrical.load_power_w, 0.0);
        approx_eq(slots.electrical.generation_power_w, -5000.0);
    }

    #[test]
    fn non_finite_active_power_is_a_typed_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Electrical {
            active_power_w: f64::NAN,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        });
        assert!(
            result.is_err(),
            "a non-finite active_power_w must be a typed error in every build profile"
        );
    }

    #[test]
    fn non_finite_reactive_power_is_a_typed_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Electrical {
            active_power_w: 0.0,
            reactive_power_var: f64::INFINITY,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        });
        assert!(
            result.is_err(),
            "a non-finite reactive_power_var must be a typed error in every build profile"
        );
    }

    #[test]
    fn zero_active_power_routes_to_load() {
        let mut slots = PortSlots::default();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 0.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        approx_eq(slots.electrical.load_power_w, 0.0);
        approx_eq(slots.electrical.generation_power_w, 0.0);
    }

    #[test]
    fn radiant_gain_w_tracked_in_accumulator() {
        let zone = ZoneId(1);
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };

        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 140.0,
                radiant_gain_w: 60.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: 100.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::HvacHeating,
            })
            .unwrap();

        approx_eq(slots.thermal[0].sensible_gain_w, 240.0);
        approx_eq(slots.thermal[0].radiant_gain_w, 60.0);
        approx_eq(
            slots.thermal[0].radiant_for_category(ThermalCategory::InternalGain),
            60.0,
        );
        approx_eq(
            slots.thermal[0].radiant_for_category(ThermalCategory::HvacHeating),
            0.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::InternalGain),
            140.0,
        );
        approx_eq(
            slots.thermal[0].sensible_for_category(ThermalCategory::HvacHeating),
            100.0,
        );

        slots.zero();
        approx_eq(slots.thermal[0].radiant_gain_w, 0.0);
        approx_eq(
            slots.thermal[0].radiant_for_category(ThermalCategory::InternalGain),
            0.0,
        );
    }

    #[test]
    fn humidity_port_accumulates_mass_flow_per_zone() {
        let zone = ZoneId(1);
        let mut slots = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            humidity: vec![HumidityAccumulator::new(zone)],
            ..Default::default()
        };

        slots
            .accumulate(&PortContribution::Humidity {
                zone,
                moisture_mass_flow_kg_s: -0.000_5,
                paired_latent_gain_w: -100.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Humidity {
                zone,
                moisture_mass_flow_kg_s: -0.000_3,
                paired_latent_gain_w: -50.0,
            })
            .unwrap();

        approx_eq(slots.humidity[0].moisture_mass_flow_kg_s, -0.000_8);
        approx_eq(slots.humidity[0].paired_latent_gain_w, -150.0);
    }

    #[test]
    fn humidity_port_undeclared_zone_returns_error() {
        let mut slots = PortSlots::default();
        let result = slots.accumulate(&PortContribution::Humidity {
            zone: ZoneId(99),
            moisture_mass_flow_kg_s: 0.001,
            paired_latent_gain_w: 0.0,
        });
        assert!(result.is_err());
    }

    #[test]
    fn humidity_declaration_creates_accumulator() {
        let decls = &[
            PortDeclaration::humidity(ZoneId(1)),
            PortDeclaration::humidity(ZoneId(2)),
            PortDeclaration::humidity(ZoneId(1)),
        ];
        let slots = PortSlots::from_declarations(decls);
        assert_eq!(slots.humidity.len(), 2);
        assert_eq!(slots.humidity[0].zone, ZoneId(1));
        assert_eq!(slots.humidity[1].zone, ZoneId(2));
    }

    #[test]
    fn humidity_accumulator_zero_clears_flow() {
        let mut acc = HumidityAccumulator::new(ZoneId(1));
        acc.add(-0.001);
        acc.add_paired(0.0005, 25.0);
        approx_eq(acc.moisture_mass_flow_kg_s, -0.0005);
        approx_eq(acc.paired_latent_gain_w, 25.0);
        acc.zero();
        approx_eq(acc.moisture_mass_flow_kg_s, 0.0);
        approx_eq(acc.paired_latent_gain_w, 0.0);
    }

    // =======================================================================
    // Fluid accumulator thermal_power_w accumulation
    // =======================================================================

    #[test]
    fn fluid_accumulator_sums_thermal_power_w() {
        let mut fluid = FluidAccumulator::new(LoopId(1), FluidType::Water);
        fluid
            .add(0.5, 60.0, 40.0, Some(4186.0), HeatTransferDirection::Source)
            .unwrap();
        fluid
            .add(0.5, 60.0, 40.0, Some(4186.0), HeatTransferDirection::Source)
            .unwrap();
        approx_eq(fluid.total_thermal_power_w, 8372.0);
    }

    #[test]
    fn fluid_accumulator_ignores_none_thermal_power_w() {
        let mut fluid = FluidAccumulator::new(LoopId(1), FluidType::Water);
        fluid
            .add(0.5, 60.0, 40.0, None, HeatTransferDirection::Source)
            .unwrap();
        fluid
            .add(0.5, 60.0, 40.0, Some(5000.0), HeatTransferDirection::Source)
            .unwrap();
        approx_eq(fluid.total_thermal_power_w, 5000.0);
    }

    #[test]
    fn fluid_accumulator_zero_clears_thermal_power_w() {
        let mut fluid = FluidAccumulator::new(LoopId(1), FluidType::Water);
        fluid
            .add(0.5, 60.0, 40.0, Some(4186.0), HeatTransferDirection::Source)
            .unwrap();
        approx_eq(fluid.total_thermal_power_w, 4186.0);
        fluid.zero();
        approx_eq(fluid.total_thermal_power_w, 0.0);
        approx_eq(fluid.total_flow_kg_s, 0.0);
    }

    #[test]
    fn fluid_port_contribution_routes_thermal_power_w_to_accumulator() {
        let mut slots = PortSlots {
            fluid: vec![FluidAccumulator::new(LoopId(7), FluidType::Water)],
            ..Default::default()
        };
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(7),
                flow_rate_kg_s: 0.5,
                supply_temp_c: 60.0,
                return_temp_c: 40.0,
                fluid_type: FluidType::Water,
                thermal_power_w: Some(4186.0),
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        approx_eq(slots.fluid[0].total_thermal_power_w, 4186.0);
    }

    // =======================================================================
    // PortContribution unit consistency: all power fields in W
    // =======================================================================

    #[test]
    fn all_power_contributions_use_watts() {
        // Verify that all PortContribution variants with power fields use
        // W-scoped naming and physically plausible W-range values (tens to
        // thousands of watts for residential equipment). This test exists
        // to catch a factor-1000 error if a future contributor reintroduces
        // a kW-scaled field.

        // Electrical with a 1.5 kW load → 1500 W active_power_w.
        let electrical = PortContribution::Electrical {
            active_power_w: 1500.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        };
        match electrical {
            PortContribution::Electrical { active_power_w, .. } => {
                assert!(
                    active_power_w > 100.0,
                    "active_power_w should be in W range"
                );
                assert!(
                    active_power_w < 100_000.0,
                    "active_power_w exceeds plausible residential W"
                );
            }
            _ => unreachable!(),
        }

        // Thermal — sensible_gain_w already uses W suffix.
        let thermal = PortContribution::Thermal {
            zone: ZoneId(1),
            sensible_gain_w: 500.0,
            radiant_gain_w: 300.0,
            latent_gain_w: 100.0,
            category: ThermalCategory::InternalGain,
        };
        match thermal {
            PortContribution::Thermal {
                sensible_gain_w, ..
            } => {
                assert!(
                    sensible_gain_w < 100_000.0,
                    "sensible_gain_w exceeds plausible W magnitude"
                );
            }
            _ => unreachable!(),
        }

        // Fuel — consumption_w already uses W suffix.
        let fuel = PortContribution::Fuel {
            fuel_type: FuelType::Gas,
            consumption_w: 5000.0,
        };
        match fuel {
            PortContribution::Fuel { consumption_w, .. } => {
                assert!(
                    consumption_w < 1_000_000.0,
                    "consumption_w exceeds plausible W magnitude"
                );
            }
            _ => unreachable!(),
        }

        // Fluid — thermal_power_w already uses W suffix.
        let fluid = PortContribution::Fluid {
            loop_id: LoopId(1),
            flow_rate_kg_s: 0.1,
            supply_temp_c: 60.0,
            return_temp_c: 40.0,
            fluid_type: FluidType::Water,
            thermal_power_w: Some(4186.0),
            node_id: FluidNodeId(0),
            direction: HeatTransferDirection::Source,
        };
        match fluid {
            PortContribution::Fluid {
                thermal_power_w, ..
            } => {
                assert!(
                    thermal_power_w.is_some_and(|w| w > 0.0 && w < 1_000_000.0),
                    "thermal_power_w should be in W range"
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn from_declarations_only_creates_accumulators_for_declared_zones() {
        // Only ZoneId(1) is declared. No accumulator should exist for ZoneId(2).
        let decls = &[PortDeclaration::thermal(ZoneId(1))];
        let slots = PortSlots::from_declarations(decls);
        assert_eq!(slots.thermal.len(), 1);
        assert_eq!(slots.thermal[0].zone, ZoneId(1));
        assert!(!slots.thermal.iter().any(|t| t.zone == ZoneId(2)));
    }

    #[test]
    fn accumulate_to_zone_without_equipment_declarant_returns_error() {
        // Wire-to-slot safety: only declared zones get accumulators.
        // Accumulating to an undeclared zone must fail.
        let decls = &[PortDeclaration::thermal(ZoneId(1))];
        let mut slots = PortSlots::from_declarations(decls);
        let result = slots.accumulate(&PortContribution::Thermal {
            zone: ZoneId(999),
            sensible_gain_w: 500.0,
            radiant_gain_w: 0.0,
            latent_gain_w: 0.0,
            category: ThermalCategory::HvacHeating,
        });
        assert!(result.is_err());
    }

    #[test]
    fn extend_from_declarations_preserves_existing_slots_and_appends_new_ones() {
        let initial = [
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(2)),
            PortDeclaration::humidity(ZoneId(1)),
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::electrical_on_bus(BusId(1)),
            PortDeclaration::custom(DomainId(1)),
            PortDeclaration::electrical(),
            PortDeclaration::fuel(),
        ];
        let mut slots = PortSlots::from_declarations(&initial);
        slots
            .accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: 125.0,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::HvacHeating,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Thermal {
                zone: ZoneId(2),
                sensible_gain_w: -40.0,
                radiant_gain_w: 5.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::HvacCooling,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Humidity {
                zone: ZoneId(1),
                moisture_mass_flow_kg_s: 0.002,
                paired_latent_gain_w: 0.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Fluid {
                loop_id: LoopId(1),
                flow_rate_kg_s: 0.4,
                supply_temp_c: 55.0,
                return_temp_c: 45.0,
                fluid_type: FluidType::Water,
                thermal_power_w: Some(4186.0),
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Electrical {
                active_power_w: 900.0,
                reactive_power_var: 12.0,
                bus_id: BusId(1),
                switchover_unserved_w: 0.0,
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Custom {
                domain_id: DomainId(1),
                payload: [3.0; CUSTOM_PAYLOAD_LEN],
            })
            .unwrap();
        slots
            .accumulate(&PortContribution::Fuel {
                fuel_type: FuelType::Gas,
                consumption_w: 4000.0,
            })
            .unwrap();

        let existing_thermal = slots.thermal.clone();
        let existing_humidity = slots.humidity.clone();
        let existing_fluid = slots.fluid.clone();
        let existing_sub_buses = slots.electrical_sub_buses.clone();
        let existing_custom = slots.custom.clone();
        let existing_electrical = slots.electrical;
        let existing_fuel = slots.fuel;

        let known_zones = HashSet::from([ZoneId(1), ZoneId(2), ZoneId(3)]);
        let live_loop_types = HashMap::from([(LoopId(1), FluidType::Water)]);
        let declarations = [
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(3)),
            PortDeclaration::humidity(ZoneId(1)),
            PortDeclaration::humidity(ZoneId(2)),
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::fluid_with_node(LoopId(1), FluidType::Water, FluidNodeId(2)),
            PortDeclaration::fluid(LoopId(2), FluidType::Glycol),
            PortDeclaration::electrical(),
            PortDeclaration::electrical_on_bus(BusId(1)),
            PortDeclaration::custom(DomainId(1)),
            PortDeclaration::fuel(),
        ];

        let extension = slots
            .extend_from_declarations(&declarations, &known_zones, &live_loop_types)
            .expect("declarations extend the live table");
        assert!(!extension.is_empty());

        assert_eq!(
            slots.thermal[..existing_thermal.len()],
            existing_thermal[..],
            "existing thermal accumulators keep their order and values"
        );
        assert_eq!(slots.thermal.len(), existing_thermal.len() + 1);
        assert_eq!(slots.thermal.last().unwrap().zone, ZoneId(3));
        assert_eq!(slots.thermal.last().unwrap().sensible_gain_w, 0.0);

        assert_eq!(
            slots.humidity[..existing_humidity.len()],
            existing_humidity[..],
            "existing humidity accumulators keep their order and values"
        );
        assert_eq!(slots.humidity.len(), existing_humidity.len() + 1);
        assert_eq!(slots.humidity.last().unwrap().zone, ZoneId(2));

        assert_eq!(
            slots.fluid[..existing_fluid.len()],
            existing_fluid[..],
            "existing fluid accumulators keep their order and values"
        );
        assert_eq!(slots.fluid.len(), existing_fluid.len() + 2);
        assert_eq!(slots.fluid[1].loop_id, LoopId(1));
        assert_eq!(slots.fluid[1].node_id, FluidNodeId(2));
        assert_eq!(slots.fluid[2].loop_id, LoopId(2));
        assert_eq!(slots.fluid[2].fluid_type, FluidType::Glycol);

        assert_eq!(
            slots.electrical_sub_buses, existing_sub_buses,
            "an existing sub-bus declaration must not mutate the sub-bus table"
        );
        assert_eq!(
            slots.custom, existing_custom,
            "an existing custom declaration must not mutate the custom table"
        );
        assert_eq!(slots.electrical, existing_electrical);
        assert_eq!(slots.fuel, existing_fuel);

        let merged_loop_types = extension.merged_loop_types(&live_loop_types);
        assert_eq!(
            merged_loop_types,
            HashMap::from([
                (LoopId(1), FluidType::Water),
                (LoopId(2), FluidType::Glycol),
            ])
        );

        let snapshot = slots.clone();
        extension.apply_to(&mut slots);
        assert_eq!(
            slots, snapshot,
            "applying the same extension twice must not duplicate accumulators"
        );
        let again = slots
            .extend_from_declarations(&declarations, &known_zones, &merged_loop_types)
            .expect("already-carried declarations are a no-op");
        assert!(again.is_empty());
        assert_eq!(slots, snapshot);
    }

    #[test]
    fn extend_from_declarations_fails_closed_on_undeclared_bus_and_custom_domain() {
        let mut slots = PortSlots::from_declarations(&[PortDeclaration::electrical()]);
        let before = slots.clone();
        let known_zones = HashSet::new();
        let live_loop_types = HashMap::new();

        let err = slots
            .extend_from_declarations(
                &[PortDeclaration::electrical_on_bus(BusId(1))],
                &known_zones,
                &live_loop_types,
            )
            .expect_err("an undeclared sub-bus cannot be added to the live table");
        let message = err.to_string();
        assert!(
            message.contains("electrical_bus=Some(BusId(1))")
                && message.contains("no accumulator in the dwelling's port-slot table"),
            "the error names the bus and the frozen port-class boundary, got: {message}"
        );
        assert_eq!(slots, before);

        let err = slots
            .extend_from_declarations(
                &[PortDeclaration::custom(DomainId(9))],
                &known_zones,
                &live_loop_types,
            )
            .expect_err("an undeclared custom domain cannot be added to the live table");
        assert!(
            err.to_string().contains("custom domain"),
            "the error names the custom domain boundary, got: {err}"
        );
        assert_eq!(slots, before);
    }

    #[test]
    fn extend_from_declarations_fails_closed_on_unknown_zone_and_fluid_conflict() {
        let mut slots = PortSlots::from_declarations(&[
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
        ]);
        let before = slots.clone();
        let known_zones = HashSet::from([ZoneId(1)]);
        let live_loop_types = HashMap::from([(LoopId(1), FluidType::Water)]);

        for decl in [
            PortDeclaration::thermal(ZoneId(9)),
            PortDeclaration::humidity(ZoneId(9)),
        ] {
            let err = slots
                .extend_from_declarations(&[decl], &known_zones, &live_loop_types)
                .expect_err("a nonexistent zone must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("ZoneId(9)") && message.contains("does not exist"),
                "the error names the missing zone, got: {message}"
            );
            assert_eq!(slots, before);
        }

        let err = slots
            .extend_from_declarations(
                &[PortDeclaration::fluid(LoopId(1), FluidType::Glycol)],
                &known_zones,
                &live_loop_types,
            )
            .expect_err("a conflicting fluid type must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("LoopId(1)")
                && message.contains("Water")
                && message.contains("Glycol"),
            "the error names the loop and both fluid types, got: {message}"
        );
        assert_eq!(slots, before);

        let conflict_in_batch = [
            PortDeclaration::fluid(LoopId(2), FluidType::Water),
            PortDeclaration::fluid(LoopId(2), FluidType::Glycol),
        ];
        let err = slots
            .extend_from_declarations(&conflict_in_batch, &known_zones, &live_loop_types)
            .expect_err("a single candidate batch declaring two fluid types for one loop fails");
        assert!(
            err.to_string().contains("LoopId(2)"),
            "the error names the conflicting loop, got: {err}"
        );
        assert_eq!(slots, before);
    }

    #[test]
    fn extend_from_declarations_keeps_fuel_and_main_electrical_as_no_ops() {
        let mut slots = PortSlots::from_declarations(&[PortDeclaration::electrical()]);
        let before = slots.clone();
        let known_zones = HashSet::new();
        let live_loop_types = HashMap::new();
        let extension = slots
            .extend_from_declarations(
                &[
                    PortDeclaration::electrical(),
                    PortDeclaration::electrical_on_bus(BusId::MAIN),
                    PortDeclaration::fuel(),
                ],
                &known_zones,
                &live_loop_types,
            )
            .expect("main electrical and fuel are always present");
        assert!(extension.is_empty());
        assert_eq!(slots, before);
    }

    fn populated_layout() -> PortSlots {
        let mut slots = PortSlots::from_declarations(&[
            PortDeclaration::electrical(),
            PortDeclaration::electrical_on_bus(BusId(1)),
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(2)),
            PortDeclaration::humidity(ZoneId(1)),
            PortDeclaration::humidity(ZoneId(2)),
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::custom(DomainId(1)),
        ]);
        slots.electrical.load_power_w = 11.0;
        slots.electrical.generation_power_w = -3.0;
        slots.electrical.reactive_power_var = 2.0;
        slots.electrical_sub_buses[0].electrical.load_power_w = 5.0;
        slots.electrical_sub_buses[0].electrical.reactive_power_var = 1.0;
        slots.thermal[0].sensible_gain_w = 101.0;
        slots.thermal[0].radiant_gain_w = 7.0;
        slots.thermal[1].sensible_gain_w = 202.0;
        slots.humidity[0].moisture_mass_flow_kg_s = 0.001;
        slots.humidity[1].moisture_mass_flow_kg_s = 0.002;
        slots.fluid[0].total_thermal_power_w = 33.0;
        slots.custom[0].payload = [4.5; CUSTOM_PAYLOAD_LEN];
        slots.fuel.add(FuelType::Electric, 9.0).unwrap();
        slots.fuel.add(FuelType::Gas, 15.0).unwrap();
        slots
    }

    #[test]
    fn electrical_only_scope_copies_and_restores_only_electrical_slots() {
        let layout = populated_layout();
        let scope = PortSlotScope::resolve(
            &layout,
            &[PortDeclaration::electrical()],
            CoreCapabilities::ELECTRIC,
            &EndUse::OTHER,
            &[],
        )
        .expect("every declared slot resolves");
        assert!(scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN));
        assert!(!scope.classes().contains(PortScopeClasses::THERMAL));
        assert!(!scope.classes().contains(PortScopeClasses::FUEL));
        assert!(!scope.classes().contains(PortScopeClasses::FLUID));
        assert!(!scope.classes().contains(PortScopeClasses::CUSTOM));
        assert!(!scope.classes().contains(PortScopeClasses::HUMIDITY));
        assert!(scope.thermal_indices().is_empty());

        let source = layout.clone();
        let mut snapshot = populated_layout();
        snapshot.electrical_sub_buses[0].electrical.load_power_w = 88.0;
        snapshot.thermal[0].sensible_gain_w = 555.0;
        snapshot.thermal[1].sensible_gain_w = 666.0;
        snapshot.humidity[0].moisture_mass_flow_kg_s = 0.05;
        snapshot.humidity[1].moisture_mass_flow_kg_s = 0.06;
        snapshot.fluid[0].total_thermal_power_w = 777.0;
        snapshot.custom[0].payload = [9.0; CUSTOM_PAYLOAD_LEN];
        snapshot.fuel.add(FuelType::Electric, 30.0).unwrap();
        snapshot.fuel.add(FuelType::Gas, 40.0).unwrap();
        let snapshot_fuel_electric = snapshot.fuel.get(FuelType::Electric);
        let snapshot_fuel_gas = snapshot.fuel.get(FuelType::Gas);
        snapshot.copy_scope_from(&source, &scope);
        assert_eq!(
            snapshot.electrical.load_power_w.to_bits(),
            source.electrical.load_power_w.to_bits()
        );
        assert_eq!(
            snapshot.electrical.generation_power_w.to_bits(),
            source.electrical.generation_power_w.to_bits()
        );
        assert_eq!(
            snapshot.electrical.reactive_power_var.to_bits(),
            source.electrical.reactive_power_var.to_bits()
        );
        assert_eq!(
            snapshot.electrical_sub_buses[0].electrical.load_power_w,
            88.0
        );
        assert_eq!(snapshot.thermal[0].sensible_gain_w, 555.0);
        assert_eq!(snapshot.thermal[1].sensible_gain_w, 666.0);
        assert_eq!(snapshot.humidity[0].moisture_mass_flow_kg_s, 0.05);
        assert_eq!(snapshot.humidity[1].moisture_mass_flow_kg_s, 0.06);
        assert_eq!(snapshot.fluid[0].total_thermal_power_w, 777.0);
        assert_eq!(snapshot.custom[0].payload, [9.0; CUSTOM_PAYLOAD_LEN]);
        assert_eq!(
            snapshot.fuel.get(FuelType::Electric),
            snapshot_fuel_electric
        );
        assert_eq!(snapshot.fuel.get(FuelType::Gas), snapshot_fuel_gas);

        let mut restored = layout.clone();
        restored.electrical.load_power_w = 999.0;
        restored.thermal[0].sensible_gain_w = 888.0;
        restored.fuel.add(FuelType::Gas, 77.0).unwrap();
        restored.restore_scope_from(&snapshot, &scope);
        assert_eq!(
            restored.electrical.load_power_w.to_bits(),
            source.electrical.load_power_w.to_bits()
        );
        assert_eq!(restored.thermal[0].sensible_gain_w, 888.0);
        assert_eq!(restored.thermal[1].sensible_gain_w, 202.0);
        assert_eq!(restored.fuel.get(FuelType::Gas), 92.0);
        assert_eq!(restored.humidity[1].moisture_mass_flow_kg_s, 0.002);
        assert_eq!(restored.fluid[0].total_thermal_power_w, 33.0);
        assert_eq!(restored.custom[0].payload, [4.5; CUSTOM_PAYLOAD_LEN]);
    }

    #[test]
    fn single_zone_thermal_scope_copies_and_restores_only_its_zone() {
        let layout = PortSlots::from_declarations(&[
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(2)),
            PortDeclaration::thermal(ZoneId(3)),
        ]);
        let scope = PortSlotScope::resolve(
            &layout,
            &[PortDeclaration::thermal(ZoneId(2))],
            CoreCapabilities::empty(),
            &EndUse::OTHER,
            &[],
        )
        .expect("every declared slot resolves");
        assert_eq!(scope.thermal_indices(), &[1]);
        assert!(!scope.classes().contains(PortScopeClasses::FUEL));
        assert!(!scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN));

        let mut source = layout.clone();
        source.thermal[0].sensible_gain_w = 10.0;
        source.thermal[1].sensible_gain_w = 20.0;
        source.thermal[2].sensible_gain_w = 30.0;
        let mut snapshot = layout.clone();
        snapshot.thermal[0].sensible_gain_w = 111.0;
        snapshot.thermal[2].sensible_gain_w = 333.0;
        snapshot.electrical.load_power_w = 77.0;
        snapshot.copy_scope_from(&source, &scope);
        assert_eq!(snapshot.thermal[0].sensible_gain_w, 111.0);
        assert_eq!(snapshot.thermal[1].sensible_gain_w, 20.0);
        assert_eq!(snapshot.thermal[2].sensible_gain_w, 333.0);
        assert_eq!(snapshot.electrical.load_power_w, 77.0);

        let mut restored = layout.clone();
        restored.thermal[0].sensible_gain_w = 100.0;
        restored.thermal[1].sensible_gain_w = 200.0;
        restored.thermal[2].sensible_gain_w = 300.0;
        restored.electrical.load_power_w = 400.0;
        restored.restore_scope_from(&snapshot, &scope);
        assert_eq!(restored.thermal[0].sensible_gain_w, 100.0);
        assert_eq!(restored.thermal[1].sensible_gain_w, 20.0);
        assert_eq!(restored.thermal[2].sensible_gain_w, 300.0);
        assert_eq!(restored.electrical.load_power_w, 400.0);
    }

    #[test]
    fn scope_resolve_applies_capability_and_bound_zone_fallbacks() {
        let layout = PortSlots::from_declarations(&[
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(2)),
        ]);
        let scope = PortSlotScope::resolve(
            &layout,
            &[],
            CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE | CoreCapabilities::FUEL,
            &EndUse::HVAC_HEATING,
            &[ZoneId(2)],
        )
        .expect("empty declarations resolve with the capability fallbacks");
        assert!(scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN));
        assert!(scope.classes().contains(PortScopeClasses::FUEL));
        assert!(scope.classes().contains(PortScopeClasses::THERMAL));
        assert_eq!(scope.thermal_indices(), &[1]);

        let explicit_sub_bus = PortSlots::from_declarations(&[
            PortDeclaration::electrical_on_bus(BusId(3)),
            PortDeclaration::thermal(ZoneId(1)),
        ]);
        let scope = PortSlotScope::resolve(
            &explicit_sub_bus,
            &[PortDeclaration::electrical_on_bus(BusId(3))],
            CoreCapabilities::ELECTRIC,
            &EndUse::OTHER,
            &[ZoneId(1)],
        )
        .expect("the sub-bus declaration resolves");
        assert!(!scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN));
        assert!(
            scope
                .classes()
                .contains(PortScopeClasses::ELECTRICAL_SUB_BUS)
        );
        assert_eq!(scope.electrical_sub_bus_indices(), &[0]);
        assert!(
            !scope.classes().contains(PortScopeClasses::THERMAL),
            "a non-HVAC equipment's zone bindings do not widen its thermal scope"
        );
    }

    #[test]
    fn scope_resolve_fails_closed_when_a_declared_or_bound_slot_is_missing() {
        let empty = PortSlots::default();
        assert!(
            PortSlotScope::resolve(
                &empty,
                &[PortDeclaration::thermal(ZoneId(1))],
                CoreCapabilities::empty(),
                &EndUse::OTHER,
                &[],
            )
            .is_none(),
            "a declared thermal slot missing from the layout must not narrow silently"
        );
        let layout = PortSlots::from_declarations(&[PortDeclaration::electrical()]);
        assert!(
            PortSlotScope::resolve(
                &layout,
                &[],
                CoreCapabilities::empty(),
                &EndUse::HVAC_COOLING,
                &[ZoneId(9)],
            )
            .is_none(),
            "an HVAC bound zone missing from the layout must not narrow silently"
        );
        assert!(
            PortSlotScope::resolve(
                &layout,
                &[PortDeclaration {
                    port_type: PortType::Fluid,
                    zone: None,
                    loop_id: None,
                    domain_id: None,
                    fluid_type: Some(FluidType::Water),
                    fluid_node_id: None,
                    electrical_bus_id: None,
                }],
                CoreCapabilities::empty(),
                &EndUse::OTHER,
                &[],
            )
            .is_none(),
            "a malformed fluid declaration must not narrow silently"
        );
    }

    #[test]
    fn scoped_discarded_totals_sum_only_the_scoped_slots() {
        let restored = populated_layout();
        let mut polluted = restored.clone();
        polluted.thermal[0].sensible_gain_w += 10.0;
        polluted.thermal[0].radiant_gain_w += 5.0;
        polluted.thermal[1].sensible_gain_w += 40.0; // unscoped
        polluted.electrical.load_power_w += 20.0;
        polluted.electrical.reactive_power_var += 6.0;
        polluted.electrical_sub_buses[0]
            .electrical
            .generation_power_w -= 4.0;
        polluted.electrical_sub_buses[0]
            .electrical
            .reactive_power_var += 2.0;
        polluted.humidity[0].moisture_mass_flow_kg_s += 0.5; // unscoped
        polluted.fuel.add(FuelType::Electric, 3.0).unwrap();
        polluted.fuel.add(FuelType::Propane, 8.0).unwrap();

        let scope = PortSlotScope::resolve(
            &restored,
            &[
                PortDeclaration::electrical(),
                PortDeclaration::thermal(ZoneId(1)),
                PortDeclaration::fuel(),
            ],
            CoreCapabilities::ELECTRIC,
            &EndUse::OTHER,
            &[],
        )
        .expect("scope resolves");
        let totals = polluted.discarded_totals_scoped(&restored, &scope);
        assert_eq!(totals.thermal_w, 15.0);
        assert_eq!(totals.electrical_w, 20.0);
        assert_eq!(totals.electrical_var, 6.0);
        assert_eq!(totals.fuel_w, 11.0);

        let sub_bus_scope = PortSlotScope::resolve(
            &restored,
            &[
                PortDeclaration::electrical_on_bus(BusId(1)),
                PortDeclaration::humidity(ZoneId(1)),
                PortDeclaration::fluid(LoopId(1), FluidType::Water),
                PortDeclaration::custom(DomainId(1)),
            ],
            CoreCapabilities::empty(),
            &EndUse::OTHER,
            &[],
        )
        .expect("scope resolves");
        let sub_bus_totals = polluted.discarded_totals_scoped(&restored, &sub_bus_scope);
        assert_eq!(sub_bus_totals.thermal_w, 0.0);
        assert_eq!(sub_bus_totals.electrical_w, -4.0);
        assert_eq!(sub_bus_totals.electrical_var, 2.0);
        assert_eq!(sub_bus_totals.fuel_w, 0.0);
    }
}
