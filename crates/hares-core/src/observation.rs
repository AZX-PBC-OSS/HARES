//! The frozen observation plan: every RL observation field resolved once,
//! read every step into a caller-owned buffer.
//!
//! `DwellingTelemetry::to_observation_vec` resolved field names with
//! string parsing, two name-index maps and per-call allocations on every
//! step of an RL episode; the field list is fixed for the life of the
//! environment, so all of that is repeatable work. [`ObservationPlan`]
//! resolves every field once, at plan build, to a typed source (an
//! outdoor scalar, a zone or equipment index, a time feature, an actor
//! channel), failing there on an unknown field and naming it. The
//! executors — `DwellingTelemetry`'s snapshot executor and
//! `Dwelling::observe_into` (in `dwelling`) on the live
//! dwelling — write the values into a caller-owned slice with no
//! allocation, the values and NaN handling `to_observation_vec` has
//! always reported, which is now a thin wrapper over the same plan.

use chrono::Datelike;

use hares_types::{EndUse, EquipmentId, HaresError, ZoneId};

use crate::telemetry::{DwellingTelemetry, ObservationWarnOnce};

/// Number of envelope heat-flow pathways in `DwellingTelemetry::heat_flow_w`.
pub const HEAT_FLOW_CHANNEL_COUNT: usize = 9;

/// One envelope heat-flow pathway the `heat_flow[...]` observation channels
/// expose: the component-gain field it reads and its stable field label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeatFlowChannel {
    WindowConduction,
    WindowSolar,
    Wall,
    Floor,
    Roof,
    Infiltration,
    Ventilation,
    NaturalVentilation,
    InternalGains,
}

impl HeatFlowChannel {
    /// Every pathway, in the order `DwellingTelemetry::heat_flow_w`
    /// stores and the plan's positions index.
    #[cfg(test)]
    pub(crate) const ALL: [Self; HEAT_FLOW_CHANNEL_COUNT] = [
        Self::WindowConduction,
        Self::WindowSolar,
        Self::Wall,
        Self::Floor,
        Self::Roof,
        Self::Infiltration,
        Self::Ventilation,
        Self::NaturalVentilation,
        Self::InternalGains,
    ];

    /// The pathway whose label is `label`, or `None` for an unknown one.
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        match label {
            "window_conduction" => Some(Self::WindowConduction),
            "window_solar" => Some(Self::WindowSolar),
            "wall" => Some(Self::Wall),
            "floor" => Some(Self::Floor),
            "roof" => Some(Self::Roof),
            "infiltration" => Some(Self::Infiltration),
            "ventilation" => Some(Self::Ventilation),
            "natural_ventilation" => Some(Self::NaturalVentilation),
            "internal_gains" => Some(Self::InternalGains),
            _ => None,
        }
    }

    /// The pathway's position in `DwellingTelemetry::heat_flow_w`.
    #[inline]
    pub(crate) const fn position(self) -> usize {
        match self {
            Self::WindowConduction => 0,
            Self::WindowSolar => 1,
            Self::Wall => 2,
            Self::Floor => 3,
            Self::Roof => 4,
            Self::Infiltration => 5,
            Self::Ventilation => 6,
            Self::NaturalVentilation => 7,
            Self::InternalGains => 8,
        }
    }

    /// The pathway's heat flow (W) this step.
    #[inline]
    pub(crate) fn value(self, gains: &hares_envelope::EnvelopeComponentGains) -> f64 {
        match self {
            Self::WindowConduction => gains.window_heat_gain_w,
            Self::WindowSolar => gains.window_solar_w,
            Self::Wall => gains.wall_heat_gain_w,
            Self::Floor => gains.floor_heat_gain_w,
            Self::Roof => gains.roof_heat_gain_w,
            Self::Infiltration => gains.infiltration_w,
            Self::Ventilation => gains.ventilation_w,
            Self::NaturalVentilation => gains.natural_ventilation_w,
            Self::InternalGains => gains.internal_gain_w,
        }
    }

    /// Every pathway's heat flow (W) in `DwellingTelemetry::heat_flow_w`
    /// order, on the stack with zero heap allocation.
    #[inline]
    pub(crate) fn values(
        gains: &hares_envelope::EnvelopeComponentGains,
    ) -> [f64; HEAT_FLOW_CHANNEL_COUNT] {
        [
            gains.window_heat_gain_w,
            gains.window_solar_w,
            gains.wall_heat_gain_w,
            gains.floor_heat_gain_w,
            gains.roof_heat_gain_w,
            gains.infiltration_w,
            gains.ventilation_w,
            gains.natural_ventilation_w,
            gains.internal_gain_w,
        ]
    }
}

/// One resolved observation field.
#[derive(Clone)]
pub(crate) struct ObservationSource {
    /// The field's own spelling, for the executor's error messages.
    pub(crate) field: String,
    pub(crate) kind: ObservationKind,
}

impl ObservationSource {
    /// Whether the source reads a non-air RC thermal mass node: the one
    /// channel class whose binding an envelope patch can invalidate, since
    /// a retrofit rebuilds the RC topology and its node ids.
    pub(crate) fn binds_mass_node_temp(&self) -> bool {
        matches!(self.kind, ObservationKind::MassNodeTemp { .. })
    }

    /// The source's unit, in the output vocabulary's own symbols: the
    /// quantity the field reads is the catalogue's quantity space, so
    /// the unit is the catalogue's spelling of it. An actor telemetry
    /// channel's unit is the empty unit, honestly: the engine does not
    /// know the channel's unit.
    pub(crate) fn unit(&self) -> hares_types::Unit {
        match &self.kind {
            ObservationKind::OutdoorTemp
            | ObservationKind::ZoneTemperature { .. }
            | ObservationKind::SetpointHeat { .. }
            | ObservationKind::SetpointCool { .. }
            | ObservationKind::ConditionedLivingAirTempC
            | ObservationKind::MassNodeTemp { .. } => hares_types::Unit::Celsius,
            ObservationKind::OutdoorHumidityRatio => hares_types::Unit::KilogramPerKilogram,
            ObservationKind::TotalPowerW
            | ObservationKind::GridInterchangeW
            | ObservationKind::ZoneEnergyBalance { .. }
            | ObservationKind::EquipmentPower { .. }
            | ObservationKind::GasPowerW
            | ObservationKind::EndUseElectric { .. }
            | ObservationKind::EndUseFuel { .. }
            | ObservationKind::HeatFlow { .. } => hares_types::Unit::Watt,
            ObservationKind::PanelHeadroomW => hares_types::Unit::Watt,
            ObservationKind::PanelHeadroomVa => hares_types::Unit::VoltAmpere,
            ObservationKind::ReactivePowerVar => hares_types::Unit::VoltAmpereReactive,
            ObservationKind::Islanded
            | ObservationKind::EvConnected { .. }
            | ObservationKind::RemoteDrAddressable { .. } => hares_types::Unit::Boolean,
            ObservationKind::GridFrequencyHz | ObservationKind::NominalFrequencyHz => {
                hares_types::Unit::Hertz
            }
            ObservationKind::BusVoltagePu
            | ObservationKind::TimeSin
            | ObservationKind::TimeCos
            | ObservationKind::ClockHour
            | ObservationKind::ClockDay => hares_types::Unit::Dimensionless,
            ObservationKind::EquipmentSoc { .. }
            | ObservationKind::EvConnectedSoc { .. }
            | ObservationKind::AuxStripFrac => hares_types::Unit::Fraction,
            ObservationKind::ScheduleRow => hares_types::Unit::Code,
            ObservationKind::OccupantsPresent
            | ObservationKind::ClockStep
            | ObservationKind::DrNonAddressableSignals => hares_types::Unit::Count,
            ObservationKind::ActorDot { .. } | ObservationKind::ActorBare { .. } => {
                hares_types::Unit::None
            }
            ObservationKind::Missing { unit, .. } => *unit,
        }
    }
}

/// Which setpoint column a zone field reads.
pub(crate) enum SetpointSide {
    Heat,
    Cool,
}

/// What a plan build does when a field's binding target is absent from the
/// observation surface. The strict single-dwelling plan refuses the field
/// ([`Self::Error`]); a fleet batch plan compiles every dwelling under
/// [`Self::NaN`] so one home's absent channel does not fail the whole batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingFieldPolicy {
    /// Refuse the field at plan build, naming it.
    Error,
    /// Resolve the field to its channel's placeholder instead of refusing
    /// the plan: an absent power channel writes `0.0` (it carries no
    /// flow), and every other absent channel's state is unknown, so it
    /// writes `NaN`. The compiled plan reports which fields took the
    /// placeholder through [`ObservationPlan::field_bindings`].
    NaN,
}

/// How one planned field bound against the dwelling the plan was built
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldBinding {
    /// The field resolved to a concrete source this dwelling carries.
    Bound,
    /// The dwelling does not carry the field's target: a
    /// [`MissingFieldPolicy::NaN`] plan fills the channel's placeholder,
    /// and the strict [`MissingFieldPolicy::Error`] plan refuses the field
    /// instead.
    Missing,
}

/// The placeholder an absent field writes under
/// [`MissingFieldPolicy::NaN`]: a missing power or flow channel carries no
/// flow ([`Self::Zero`]); every other missing channel's value is unknown
/// ([`Self::Nan`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingObservation {
    Zero,
    Nan,
}

impl MissingObservation {
    /// The placeholder's value.
    pub(crate) fn value(self) -> f64 {
        match self {
            Self::Zero => 0.0,
            Self::Nan => f64::NAN,
        }
    }
}

/// Where one field's value comes from, resolved at plan build or during a
/// direct snapshot read. Parameterized over the string storage `S` so one-shot
/// telemetry reads borrow `&str` without heap allocation while frozen
/// [`ObservationPlan`]s own `String`s.
#[derive(Clone)]
pub(crate) enum ObservationKind<S = String> {
    OutdoorTemp,
    OutdoorHumidityRatio,
    TotalPowerW,
    ReactivePowerVar,
    /// The instantaneous unity-power-factor active import headroom (W) below
    /// the declared panel capacity at the current reactive power.
    PanelHeadroomW,
    /// The instantaneous apparent-power headroom (VA) below the declared panel
    /// capacity.
    PanelHeadroomVa,
    GridInterchangeW,
    Islanded,
    /// Per-step count of broadcast `ByEndUse` active DR signals skipped as
    /// structured expected non-delivery on explicitly not-addressable HVAC
    /// units.
    DrNonAddressableSignals,
    /// The equipment at `position` in dwelling order, bound to its
    /// never-reused id: 1.0 when remote DR addressable, 0.0 when explicitly
    /// not addressable, and `NaN` for unspecified HVAC metadata or non-HVAC
    /// equipment.
    RemoteDrAddressable {
        id: EquipmentId,
        position: usize,
    },
    BusVoltagePu,
    /// The instantaneous grid frequency (Hz): the service frequency or a
    /// runtime disturbance's value.
    GridFrequencyHz,
    /// The declared nominal grid service frequency (Hz), invariant under
    /// runtime disturbances.
    NominalFrequencyHz,
    /// The zone at `position` in the sorted-zone-id order; `id` is the
    /// zone's own id, so the dwelling executor finds it without sorting.
    ZoneTemperature {
        id: ZoneId,
        position: usize,
    },
    SetpointHeat {
        id: ZoneId,
        position: usize,
    },
    SetpointCool {
        id: ZoneId,
        position: usize,
    },
    ZoneEnergyBalance {
        id: ZoneId,
        position: usize,
    },
    /// The equipment at `position` in dwelling order, bound to the
    /// descriptor's never-reused `id`: the snapshot executor reads the
    /// position (the snapshot's roster is frozen at capture), the live
    /// dwelling executor resolves the id so a roster change can never
    /// shift a planned field onto another unit.
    EquipmentSoc {
        id: EquipmentId,
        position: usize,
    },
    EquipmentPower {
        id: EquipmentId,
        position: usize,
    },
    /// The completed step's total combustion fuel power (W). Step-derived:
    /// `NaN` while the step diagnostics are not valid.
    GasPowerW,
    /// The volume-weighted mean conditioned-zone air temperature (C).
    ConditionedLivingAirTempC,
    /// The non-air RC thermal mass node at `position` in the sorted node
    /// list, bound to the node's stable id; `position` indexes the snapshot's
    /// mass-node list, the live executor resolves the id.
    MassNodeTemp {
        id: hares_envelope::NodeId,
        position: usize,
    },
    /// The electric-resistance strip fraction across the dwelling. Step-derived:
    /// `NaN` while the step diagnostics are not valid or no electric backup
    /// hardware exists.
    AuxStripFrac,
    /// The EV at `position` in dwelling order, bound to its never-reused id:
    /// 1.0 for `HomePluggedIn`, 0.0 for away or disconnected.
    EvConnected {
        id: EquipmentId,
        position: usize,
    },
    /// The EV at `position` in dwelling order, bound to its never-reused id:
    /// its SOC when `HomePluggedIn`, `NaN` otherwise.
    EvConnectedSoc {
        id: EquipmentId,
        position: usize,
    },
    /// The electric power (W) booked to one standard end use (`position`
    /// indexes `EndUse::STANDARD_END_USES`). Step-derived.
    EndUseElectric {
        position: usize,
    },
    /// The fuel power (W) booked to one standard end use (`position`
    /// indexes `EndUse::STANDARD_END_USES`). Step-derived.
    EndUseFuel {
        position: usize,
    },
    /// One envelope heat-flow pathway: `position` indexes
    /// `DwellingTelemetry::heat_flow_w` (the `HeatFlowChannel::ALL` order).
    /// Step-derived.
    HeatFlow {
        channel: HeatFlowChannel,
        position: usize,
    },
    TimeSin,
    TimeCos,
    /// The environment's published schedule row for the step, converted to
    /// `f64`: a zero-based row index on the simulation step grid, selected
    /// by the table's timestamp origin (calendar addressing for a
    /// synthetic annual table, elapsed seconds divided by the sim step
    /// from the first timestamp for an explicitly timestamped one). Every
    /// origin wraps cyclically, and an upsampled table's published row
    /// divides by `schedule_upsample_factor` once more to reach its held
    /// source row. NaN when the state carries no schedule row.
    ScheduleRow,
    /// The occupant count the occupancy gains read this step: the
    /// schedule's occupancy column value times the resident scale. 0.0
    /// when the dwelling carries no occupancy column (an intentionally
    /// unoccupied dwelling); NaN before the first step, where no
    /// schedule row has been read yet.
    OccupantsPresent,
    /// The step's own start instant's fractional local hour, in [0, 24):
    /// the same wall-clock the step dict's timestamp carries.
    ClockHour,
    /// The step's start instant's local date's day of year (1-based; the
    /// clock's own date mapping carries the 365-day rule's Feb 29 skip).
    ClockDay,
    /// The dwelling's step index.
    ClockStep,
    /// `<actor>.<channel>`: the actor found by name, the channel in its
    /// published telemetry.
    ActorDot {
        actor: S,
        channel: S,
    },
    /// A bare name resolved against the actors in sorted-name order.
    ActorBare {
        channel: S,
    },
    /// A field whose binding target the surface does not carry, resolved
    /// under [`MissingFieldPolicy::NaN`]: the field's declared unit and the
    /// placeholder its executor writes. The strict single-dwelling plan
    /// never builds one.
    Missing {
        unit: hares_types::Unit,
        fill: MissingObservation,
    },
}

impl<S> ObservationKind<S> {
    /// Whether the field reads transient or port state that is only valid
    /// after a completed step: `gas_power_w`, `aux_strip_frac`, the
    /// per-end-use rollups and the envelope heat flows. The executors gate
    /// these to `NaN` while the dwelling's step diagnostics are invalid, so
    /// a restored run never reports a plausible stale zero.
    #[inline]
    pub(crate) fn is_step_derived(&self) -> bool {
        matches!(
            self,
            Self::GasPowerW
                | Self::AuxStripFrac
                | Self::EndUseElectric { .. }
                | Self::EndUseFuel { .. }
                | Self::HeatFlow { .. }
        )
    }
}

impl ObservationKind<&str> {
    fn into_owned(self) -> ObservationKind<String> {
        match self {
            Self::OutdoorTemp => ObservationKind::OutdoorTemp,
            Self::OutdoorHumidityRatio => ObservationKind::OutdoorHumidityRatio,
            Self::TotalPowerW => ObservationKind::TotalPowerW,
            Self::ReactivePowerVar => ObservationKind::ReactivePowerVar,
            Self::PanelHeadroomW => ObservationKind::PanelHeadroomW,
            Self::PanelHeadroomVa => ObservationKind::PanelHeadroomVa,
            Self::GridInterchangeW => ObservationKind::GridInterchangeW,
            Self::Islanded => ObservationKind::Islanded,
            Self::DrNonAddressableSignals => ObservationKind::DrNonAddressableSignals,
            Self::RemoteDrAddressable { id, position } => {
                ObservationKind::RemoteDrAddressable { id, position }
            }
            Self::BusVoltagePu => ObservationKind::BusVoltagePu,
            Self::GridFrequencyHz => ObservationKind::GridFrequencyHz,
            Self::NominalFrequencyHz => ObservationKind::NominalFrequencyHz,
            Self::ZoneTemperature { id, position } => {
                ObservationKind::ZoneTemperature { id, position }
            }
            Self::SetpointHeat { id, position } => ObservationKind::SetpointHeat { id, position },
            Self::SetpointCool { id, position } => ObservationKind::SetpointCool { id, position },
            Self::ZoneEnergyBalance { id, position } => {
                ObservationKind::ZoneEnergyBalance { id, position }
            }
            Self::EquipmentSoc { id, position } => ObservationKind::EquipmentSoc { id, position },
            Self::EquipmentPower { id, position } => {
                ObservationKind::EquipmentPower { id, position }
            }
            Self::GasPowerW => ObservationKind::GasPowerW,
            Self::ConditionedLivingAirTempC => ObservationKind::ConditionedLivingAirTempC,
            Self::MassNodeTemp { id, position } => ObservationKind::MassNodeTemp { id, position },
            Self::AuxStripFrac => ObservationKind::AuxStripFrac,
            Self::EvConnected { id, position } => ObservationKind::EvConnected { id, position },
            Self::EvConnectedSoc { id, position } => {
                ObservationKind::EvConnectedSoc { id, position }
            }
            Self::EndUseElectric { position } => ObservationKind::EndUseElectric { position },
            Self::EndUseFuel { position } => ObservationKind::EndUseFuel { position },
            Self::HeatFlow { channel, position } => ObservationKind::HeatFlow { channel, position },
            Self::TimeSin => ObservationKind::TimeSin,
            Self::TimeCos => ObservationKind::TimeCos,
            Self::ScheduleRow => ObservationKind::ScheduleRow,
            Self::OccupantsPresent => ObservationKind::OccupantsPresent,
            Self::ClockHour => ObservationKind::ClockHour,
            Self::ClockDay => ObservationKind::ClockDay,
            Self::ClockStep => ObservationKind::ClockStep,
            Self::ActorDot { actor, channel } => ObservationKind::ActorDot {
                actor: actor.to_string(),
                channel: channel.to_string(),
            },
            Self::ActorBare { channel } => ObservationKind::ActorBare {
                channel: channel.to_string(),
            },
            Self::Missing { unit, fill } => ObservationKind::Missing { unit, fill },
        }
    }
}

/// Borrowed view of the names a plan resolves against: the zone names in the
/// sorted-zone-id order the telemetry reports (each with its id), the equipment
/// names in dwelling order (each with its never-reused id), the EV equipment
/// among them (name, id, dwelling position), the sorted non-air RC mass nodes,
/// and the actors' published channels in sorted actor-name order.
pub(crate) struct ObservationSurface<'a> {
    pub zone_names: Vec<(&'a str, ZoneId)>,
    pub equipment: Vec<(&'a str, EquipmentId)>,
    /// The EV equipment, in dwelling order: name, id and dwelling position.
    pub ev_equipment: Vec<(&'a str, EquipmentId, usize)>,
    /// The non-air RC mass nodes `(NodeId, state_idx)`, sorted ascending by `NodeId.0`.
    pub mass_nodes: &'a [(hares_envelope::NodeId, usize)],
    /// Actor names and their published channel names, sorted ascending by actor name.
    pub actors: Vec<(&'a str, Vec<&'a str>)>,
}

/// Zero-allocation lookup interface shared by [`ObservationSurface`] (live
/// dwelling plan build) and [`DwellingTelemetry`] (snapshot plan build and
/// one-shot `observation_vec`), so both paths execute the exact same field
/// resolver without building throwaway maps or cloning strings.
trait ObservationLookup {
    fn find_zone(&self, name: &str) -> Option<(ZoneId, usize)>;
    fn find_equipment(&self, name: &str) -> Option<(EquipmentId, usize)>;
    fn find_ev(&self, name: &str) -> Option<(EquipmentId, usize)>;
    /// Resolves the sole EV on this surface: `Ok((id, position))` when exactly
    /// one EV exists, `Err(count)` when zero or multiple EVs exist.
    fn single_ev(&self) -> Result<(EquipmentId, usize), usize>;
    fn find_mass_node(&self, id: hares_envelope::NodeId)
    -> Option<(hares_envelope::NodeId, usize)>;
    fn has_actor_channel(&self, actor: &str, channel: &str) -> bool;
    fn any_actor_has_channel(&self, channel: &str) -> bool;
}

/// Allocation-free equivalent of `normalize_ascii(a) == normalize_ascii(b)`.
#[inline]
fn normalized_ascii_eq(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Parses a canonical base-10 `NodeId` spelling matching `id.0.to_string()`
/// identically: rejects empty strings, signs, whitespace, and non-canonical
/// leading zeros such as `"01"`.
#[inline]
fn parse_canonical_node_id(s: &str) -> Option<hares_envelope::NodeId> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || (bytes.len() > 1 && bytes[0] == b'0') {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.parse::<u32>().ok().map(hares_envelope::NodeId)
}

impl ObservationLookup for ObservationSurface<'_> {
    fn find_zone(&self, name: &str) -> Option<(ZoneId, usize)> {
        self.zone_names
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (zone_name, _))| normalized_ascii_eq(zone_name, name))
            .map(|(position, &(_, id))| (id, position))
    }

    fn find_equipment(&self, name: &str) -> Option<(EquipmentId, usize)> {
        self.equipment
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (equip_name, _))| normalized_ascii_eq(equip_name, name))
            .map(|(position, &(_, id))| (id, position))
    }

    fn find_ev(&self, name: &str) -> Option<(EquipmentId, usize)> {
        self.ev_equipment
            .iter()
            .rev()
            .find(|(ev_name, _, _)| normalized_ascii_eq(ev_name, name))
            .map(|&(_, id, position)| (id, position))
    }

    fn single_ev(&self) -> Result<(EquipmentId, usize), usize> {
        match self.ev_equipment.as_slice() {
            [(_, id, position)] => Ok((*id, *position)),
            other => Err(other.len()),
        }
    }

    fn find_mass_node(
        &self,
        id: hares_envelope::NodeId,
    ) -> Option<(hares_envelope::NodeId, usize)> {
        self.mass_nodes
            .binary_search_by_key(&id.0, |&(node_id, _)| node_id.0)
            .ok()
            .map(|position| (id, position))
    }

    fn has_actor_channel(&self, actor: &str, channel: &str) -> bool {
        self.actors
            .binary_search_by_key(&actor, |&(name, _)| name)
            .ok()
            .is_some_and(|idx| self.actors[idx].1.contains(&channel))
    }

    fn any_actor_has_channel(&self, channel: &str) -> bool {
        self.actors
            .iter()
            .any(|(_, channels)| channels.contains(&channel))
    }
}

impl ObservationLookup for DwellingTelemetry {
    fn find_zone(&self, name: &str) -> Option<(ZoneId, usize)> {
        self.zone_names
            .iter()
            .enumerate()
            .rev()
            .find(|(_, zone_name)| normalized_ascii_eq(zone_name, name))
            .map(|(position, _)| (ZoneId(0), position))
    }

    fn find_equipment(&self, name: &str) -> Option<(EquipmentId, usize)> {
        self.equipment_names
            .iter()
            .enumerate()
            .rev()
            .find(|(_, equip_name)| normalized_ascii_eq(equip_name, name))
            .map(|(position, _)| (EquipmentId(0), position))
    }

    fn find_ev(&self, name: &str) -> Option<(EquipmentId, usize)> {
        if self.equipment_ev_connected.is_empty() {
            return None;
        }
        self.equipment_names
            .iter()
            .zip(&self.equipment_ev_connected)
            .enumerate()
            .rev()
            .find(|(_, (equip_name, connected))| {
                connected.is_some() && normalized_ascii_eq(equip_name, name)
            })
            .map(|(position, _)| (EquipmentId(0), position))
    }

    fn single_ev(&self) -> Result<(EquipmentId, usize), usize> {
        let mut count = 0usize;
        let mut sole_position = 0usize;
        for (position, connected) in self.equipment_ev_connected.iter().enumerate() {
            if connected.is_some() {
                count += 1;
                sole_position = position;
            }
        }
        if count == 1 {
            Ok((EquipmentId(0), sole_position))
        } else {
            Err(count)
        }
    }

    fn find_mass_node(
        &self,
        id: hares_envelope::NodeId,
    ) -> Option<(hares_envelope::NodeId, usize)> {
        self.mass_node_temperatures
            .binary_search_by_key(&id.0, |&(node_id, _)| node_id.0)
            .ok()
            .map(|position| (id, position))
    }

    fn has_actor_channel(&self, actor: &str, channel: &str) -> bool {
        self.actor_telemetry
            .get(actor)
            .is_some_and(|channels| channels.contains_key(channel))
    }

    fn any_actor_has_channel(&self, channel: &str) -> bool {
        self.actor_telemetry
            .values()
            .any(|channels| channels.contains_key(channel))
    }
}

/// The thermal topology epoch an as-assembled dwelling carries: no envelope
/// patch has rebuilt its RC network yet.
pub(crate) const AS_ASSEMBLED_THERMAL_EPOCH: u64 = 0;

/// The frozen per-step observation layout: every field's typed source,
/// resolved once.
#[derive(Clone)]
pub struct ObservationPlan {
    sources: Vec<ObservationSource>,
    /// The actor names in the sorted-name order the bare-name fallback
    /// searches.
    actor_order: Vec<String>,
    /// The thermal topology epoch the plan's mass-node bindings were
    /// resolved against: `Some(epoch)` iff the plan binds at least one
    /// `mass_node_temp[...]` channel, `None` when every source reads zone,
    /// equipment, power, weather, or heat-flow state that an envelope
    /// patch does not renumber. Stamped to the caller-supplied current
    /// epoch at plan build ([`AS_ASSEMBLED_THERMAL_EPOCH`] for a freshly
    /// assembled dwelling) and restamped through
    /// [`Self::with_thermal_epoch`] only on a freshly rebuilt or
    /// re-resolved plan; [`Self::check_thermal_epoch`] fails closed once the
    /// living topology has moved on.
    required_thermal_epoch: Option<u64>,
}

impl ObservationPlan {
    /// Resolves every field against a telemetry snapshot's own names: the
    /// zone vectors are already in the sorted-zone-id order, and the zone
    /// ids play no part in the snapshot executor.
    #[cfg(test)]
    pub(crate) fn from_telemetry(
        telemetry: &DwellingTelemetry,
        fields: &[&str],
        warned: &mut ObservationWarnOnce,
        policy: MissingFieldPolicy,
        current_thermal_epoch: u64,
    ) -> Result<Self, HaresError> {
        let mut sources = Vec::with_capacity(fields.len());
        for &field in fields {
            let kind = resolve_field(field, telemetry, warned, policy)?.into_owned();
            sources.push(ObservationSource {
                field: field.to_string(),
                kind,
            });
        }
        let actor_order = telemetry.actor_telemetry.keys().cloned().collect();
        let required_thermal_epoch = sources
            .iter()
            .any(ObservationSource::binds_mass_node_temp)
            .then_some(current_thermal_epoch);
        Ok(Self {
            sources,
            actor_order,
            required_thermal_epoch,
        })
    }

    /// Resolves every field against the surface, failing on the first
    /// unknown field and naming it. The resolution order and error
    /// messages are `to_observation_vec`'s, so a field the plan rejects,
    /// today's string walk rejects too, and vice versa. `warned` is the
    /// run's own [`ObservationWarnOnce`] state: the actor-telemetry
    /// fallback resolutions consume it, so each warns once per run.
    pub(crate) fn from_surface(
        surface: &ObservationSurface<'_>,
        fields: &[&str],
        warned: &mut ObservationWarnOnce,
        policy: MissingFieldPolicy,
        current_thermal_epoch: u64,
    ) -> Result<Self, HaresError> {
        let mut sources = Vec::with_capacity(fields.len());
        for &field in fields {
            let kind = resolve_field(field, surface, warned, policy)?.into_owned();
            sources.push(ObservationSource {
                field: field.to_string(),
                kind,
            });
        }
        let actor_order = surface
            .actors
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect();
        let required_thermal_epoch = sources
            .iter()
            .any(ObservationSource::binds_mass_node_temp)
            .then_some(current_thermal_epoch);
        Ok(Self {
            sources,
            actor_order,
            required_thermal_epoch,
        })
    }

    pub(crate) fn sources(&self) -> &[ObservationSource] {
        &self.sources
    }

    pub(crate) fn actor_order(&self) -> &[String] {
        &self.actor_order
    }

    /// The field names the plan was built from, in plan order.
    #[must_use]
    pub fn field_names(&self) -> Vec<String> {
        self.sources
            .iter()
            .map(|source| source.field.clone())
            .collect()
    }

    /// Whether two plans describe the same ordered observation schema.
    /// Batch callers use this to keep every row of their shared output
    /// buffer on one field list without allocating names per step.
    #[must_use]
    pub fn has_same_fields(&self, other: &Self) -> bool {
        self.sources
            .iter()
            .map(|source| source.field.as_str())
            .eq(other.sources.iter().map(|source| source.field.as_str()))
    }

    /// The fields' units, in plan order: the output vocabulary's own
    /// unit per resolved source, the same single vocabulary the
    /// catalogue reports with. An actor telemetry channel's unit is
    /// `hares_types::Unit::None` (the empty unit): the engine does not
    /// know the channel's unit and the metadata says so instead of
    /// guessing one.
    #[must_use]
    pub fn field_units(&self) -> Vec<hares_types::Unit> {
        self.sources.iter().map(ObservationSource::unit).collect()
    }

    /// One binding per planned field, in plan order: whether the field
    /// bound to a concrete source on the dwelling this plan was built
    /// from, or resolved to the lenient placeholder because the dwelling
    /// does not carry its target. Every binding is
    /// [`FieldBinding::Bound`] unless the plan was built under
    /// [`MissingFieldPolicy::NaN`].
    pub fn field_bindings(&self) -> impl Iterator<Item = FieldBinding> + '_ {
        self.sources.iter().map(|source| match source.kind {
            ObservationKind::Missing { .. } => FieldBinding::Missing,
            _ => FieldBinding::Bound,
        })
    }

    /// The number of fields the plan fills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Whether the plan fills nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Whether the plan binds at least one `mass_node_temp[...]` channel:
    /// the one channel class a live envelope retrofit invalidates, since
    /// the patch rebuilds the RC thermal topology and its node ids.
    #[must_use]
    pub fn binds_mass_node_temp(&self) -> bool {
        self.sources
            .iter()
            .any(ObservationSource::binds_mass_node_temp)
    }

    /// The thermal topology epoch the plan's mass-node bindings were
    /// resolved against, or `None` when the plan binds no mass-node
    /// channel and stays valid across envelope patches.
    #[must_use]
    pub fn required_thermal_epoch(&self) -> Option<u64> {
        self.required_thermal_epoch
    }

    /// Restamps the plan's required thermal epoch metadata to
    /// `thermal_epoch`. This updates epoch metadata only; it never rebinds
    /// mass-node indices, so call it only on a plan freshly rebuilt or
    /// re-resolved against the new topology. A plan that binds no mass-node
    /// channel stays unstamped (`None`): there is nothing an envelope patch
    /// can invalidate, so recording an epoch for it would fail reads that are
    /// still correct.
    #[must_use]
    pub fn with_thermal_epoch(self, thermal_epoch: u64) -> Self {
        Self {
            required_thermal_epoch: self.binds_mass_node_temp().then_some(thermal_epoch),
            ..self
        }
    }

    /// Fails closed when the plan's mass-node bindings predate the
    /// dwelling's current thermal topology: an envelope patch rebuilds
    /// the RC network, so a plan that still names the old node ids must
    /// be rebuilt rather than read. Checks the stamped epoch metadata only
    /// (it never rebinds node indices); a plan that binds no mass-node
    /// channel passes at every epoch.
    ///
    /// # Errors
    ///
    /// [`HaresError::Control`] naming the plan's required epoch and the
    /// dwelling's current one when they differ.
    pub fn check_thermal_epoch(&self, current_thermal_epoch: u64) -> Result<(), HaresError> {
        match self.required_thermal_epoch {
            Some(required) if required != current_thermal_epoch => {
                Err(HaresError::Control(format!(
                    "observation plan requires thermal epoch {required}, but the dwelling's \
                     thermal topology is at epoch {current_thermal_epoch}; \
                     rebuild the plan after the envelope patch"
                )))
            }
            _ => Ok(()),
        }
    }
}

/// Resolves one field against `lookup`, preserving the exact resolution
/// precedence, error messages, `MissingFieldPolicy`, and `ObservationWarnOnce`
/// behavior shared by [`ObservationPlan`] and
/// [`DwellingTelemetry::observation_vec`].
fn resolve_field<'a>(
    field: &'a str,
    lookup: &impl ObservationLookup,
    warned: &mut ObservationWarnOnce,
    policy: MissingFieldPolicy,
) -> Result<ObservationKind<&'a str>, HaresError> {
    // Non-bracket scalar, alias, temporal, and clock keys resolve directly via
    // one jump-table match with zero allocations.
    match field {
        // The outdoor temperature's two spellings: the plan's canonical key
        // and the telemetry dict's `outdoor_temp_c`, which the bounds table
        // and the step dicts both carry. One resolution, the same value.
        "outdoor_temp" | "outdoor_temp_c" => return Ok(ObservationKind::OutdoorTemp),
        "outdoor_humidity_ratio" => return Ok(ObservationKind::OutdoorHumidityRatio),
        "total_power_w" => return Ok(ObservationKind::TotalPowerW),
        "reactive_power_var" => return Ok(ObservationKind::ReactivePowerVar),
        "panel_headroom_w" => return Ok(ObservationKind::PanelHeadroomW),
        "panel_headroom_va" => return Ok(ObservationKind::PanelHeadroomVa),
        "grid_interchange_w" => return Ok(ObservationKind::GridInterchangeW),
        "islanded" => return Ok(ObservationKind::Islanded),
        "dr_non_addressable_signals" => return Ok(ObservationKind::DrNonAddressableSignals),
        "bus_voltage_pu" => return Ok(ObservationKind::BusVoltagePu),
        "grid_frequency_hz" => return Ok(ObservationKind::GridFrequencyHz),
        "nominal_frequency_hz" => return Ok(ObservationKind::NominalFrequencyHz),
        "gas_power_w" => return Ok(ObservationKind::GasPowerW),
        "conditioned_living_air_temp_c" => return Ok(ObservationKind::ConditionedLivingAirTempC),
        "aux_strip_frac" => return Ok(ObservationKind::AuxStripFrac),
        // Flat aliases used in architecture docs for single-instance cases.
        "battery_soc" => {
            return missing_or_binding(
                policy,
                hares_types::Unit::Fraction,
                MissingObservation::Nan,
                single_instance_alias(lookup, "Battery", field)
                    .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
            );
        }
        "ev_soc" => {
            return missing_or_binding(
                policy,
                hares_types::Unit::Fraction,
                MissingObservation::Nan,
                single_instance_alias(lookup, "Electric Vehicle", field)
                    .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
            );
        }
        // Multiple EVs make a bare connection alias ambiguous, not absent:
        // preserve that error under either policy and require the named form.
        "ev_connected" => {
            return resolve_single_ev_alias(
                lookup,
                field,
                policy,
                hares_types::Unit::Boolean,
                |id, position| ObservationKind::EvConnected { id, position },
            );
        }
        "ev_connected_soc" => {
            return resolve_single_ev_alias(
                lookup,
                field,
                policy,
                hares_types::Unit::Fraction,
                |id, position| ObservationKind::EvConnectedSoc { id, position },
            );
        }
        // Temporal encoding: sin/cos of fractional hour for diurnal RL patterns.
        "time_sin" => return Ok(ObservationKind::TimeSin),
        "time_cos" => return Ok(ObservationKind::TimeCos),
        // The schedule, occupancy and clock fields: the engine's own state at
        // the step, ahead of the actor fallback so these names are never
        // shadowed by an actor channel's.
        "schedule_row" => return Ok(ObservationKind::ScheduleRow),
        "occupants_present" => return Ok(ObservationKind::OccupantsPresent),
        "clock_hour" => return Ok(ObservationKind::ClockHour),
        "clock_day" => return Ok(ObservationKind::ClockDay),
        "clock_step" => return Ok(ObservationKind::ClockStep),
        _ => {}
    }

    if let Some(inner) = field.strip_suffix(']')
        && let Some((prefix, name)) = inner.split_once('[')
    {
        match prefix {
            "zone_temp" => {
                let resolved = zone_binding(lookup, name, field)
                    .map(|(id, position)| ObservationKind::ZoneTemperature { id, position });
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Celsius,
                    MissingObservation::Nan,
                    resolved,
                );
            }
            "setpoint_heat" => {
                let resolved = zone_binding(lookup, name, field)
                    .map(|(id, position)| ObservationKind::SetpointHeat { id, position });
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Celsius,
                    MissingObservation::Nan,
                    resolved,
                );
            }
            "setpoint_cool" => {
                let resolved = zone_binding(lookup, name, field)
                    .map(|(id, position)| ObservationKind::SetpointCool { id, position });
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Celsius,
                    MissingObservation::Nan,
                    resolved,
                );
            }
            "zone_energy_balance" => {
                let resolved = zone_binding(lookup, name, field)
                    .map(|(id, position)| ObservationKind::ZoneEnergyBalance { id, position });
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Watt,
                    MissingObservation::Zero,
                    resolved,
                );
            }
            "equipment_soc" => {
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Fraction,
                    MissingObservation::Nan,
                    equip_binding(lookup, name, field)
                        .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
                );
            }
            "equipment_power" => {
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Watt,
                    MissingObservation::Zero,
                    equip_binding(lookup, name, field)
                        .map(|(id, position)| ObservationKind::EquipmentPower { id, position }),
                );
            }
            "remote_dr_addressable" => {
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Boolean,
                    MissingObservation::Nan,
                    equip_binding(lookup, name, field).map(|(id, position)| {
                        ObservationKind::RemoteDrAddressable { id, position }
                    }),
                );
            }
            "mass_node_temp" => {
                let resolved = parse_canonical_node_id(name)
                    .and_then(|id| lookup.find_mass_node(id))
                    .map(|(id, position)| ObservationKind::MassNodeTemp { id, position })
                    .ok_or_else(|| {
                        HaresError::Control(format!("unknown RC mass node in field `{field}`"))
                    });
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Celsius,
                    MissingObservation::Nan,
                    resolved,
                );
            }
            "ev_connected" => {
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Boolean,
                    MissingObservation::Nan,
                    ev_binding(lookup, name, field)
                        .map(|(id, position)| ObservationKind::EvConnected { id, position }),
                );
            }
            "ev_connected_soc" => {
                return missing_or_binding(
                    policy,
                    hares_types::Unit::Fraction,
                    MissingObservation::Nan,
                    ev_binding(lookup, name, field)
                        .map(|(id, position)| ObservationKind::EvConnectedSoc { id, position }),
                );
            }
            "end_use_electric_w" => {
                return end_use_position(name, field)
                    .map(|position| ObservationKind::EndUseElectric { position });
            }
            "end_use_fuel_w" => {
                return end_use_position(name, field)
                    .map(|position| ObservationKind::EndUseFuel { position });
            }
            "heat_flow" => {
                return HeatFlowChannel::from_label(name)
                    .map(|channel| ObservationKind::HeatFlow {
                        channel,
                        position: channel.position(),
                    })
                    .ok_or_else(|| {
                        HaresError::Control(format!("unknown heat-flow pathway in field `{field}`"))
                    });
            }
            _ => {}
        }
    }

    // Actor telemetry fallback: dot-separated <actor>.<channel>, then the
    // bare-name search in sorted-name order. A dot field whose channel the
    // actor does not publish falls through to the bare search of the whole
    // field, exactly as the string walk did.
    if let Some((actor_name, channel_name)) = field.split_once('.')
        && lookup.has_actor_channel(actor_name, channel_name)
    {
        warn_actor_resolution(warned, true, field, Some(channel_name));
        return Ok(ObservationKind::ActorDot {
            actor: actor_name,
            channel: channel_name,
        });
    }
    if lookup.any_actor_has_channel(field) {
        warn_actor_resolution(warned, false, field, None);
        return Ok(ObservationKind::ActorBare { channel: field });
    }

    // A renamed observation key's error names its replacement and unit.
    let renamed = match field {
        "total_power_kw" | "total_electric_kw" | "total_electric_w" => {
            Some(("total_power_w", "watts (SI)"))
        }
        "panel_headroom_kw" => Some(("panel_headroom_w", "watts (SI)")),
        "panel_headroom_kva" => Some(("panel_headroom_va", "volt-amperes (SI)")),
        _ => None,
    };
    if let Some((renamed, unit_label)) = renamed {
        return Err(HaresError::Control(format!(
            "unknown telemetry field key `{field}`: the key is `{renamed}` now, \
             and its value is {unit_label}"
        )));
    }
    Err(HaresError::Control(format!(
        "unknown telemetry field key `{field}`"
    )))
}

/// Applies the plan's [`MissingFieldPolicy`] to one field's binding: under
/// [`MissingFieldPolicy::Error`] the binding error is returned unchanged
/// (the strict single-dwelling plan); under [`MissingFieldPolicy::NaN`] an
/// absent target becomes a [`ObservationKind::Missing`] source carrying the
/// field's declared unit and the placeholder its executor writes.
fn missing_or_binding<S>(
    policy: MissingFieldPolicy,
    unit: hares_types::Unit,
    fill: MissingObservation,
    binding: Result<ObservationKind<S>, HaresError>,
) -> Result<ObservationKind<S>, HaresError> {
    match binding {
        Ok(kind) => Ok(kind),
        Err(err) => match policy {
            MissingFieldPolicy::Error => Err(err),
            MissingFieldPolicy::NaN => Ok(ObservationKind::Missing { unit, fill }),
        },
    }
}

/// Resolves an equipment bracket name to the binding the plan freezes: the
/// unit's position in dwelling order and its never-reused id.
fn equip_binding(
    lookup: &impl ObservationLookup,
    name: &str,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    lookup
        .find_equipment(name)
        .ok_or_else(|| HaresError::Control(format!("unknown equipment in field `{field}`")))
}

fn zone_binding(
    lookup: &impl ObservationLookup,
    name: &str,
    field: &str,
) -> Result<(ZoneId, usize), HaresError> {
    lookup
        .find_zone(name)
        .ok_or_else(|| HaresError::Control(format!("unknown zone in field `{field}`")))
}

fn single_instance_alias(
    lookup: &impl ObservationLookup,
    canonical_name: &str,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    lookup.find_equipment(canonical_name).ok_or_else(|| {
        HaresError::Control(format!(
            "field `{field}` alias requires `{canonical_name}` equipment"
        ))
    })
}

/// Resolves an `ev_connected[Name]` / `ev_connected_soc[Name]` bracket name
/// against the dwelling's EV equipment, so a non-EV name is rejected at plan
/// build rather than read as a silent zero.
fn ev_binding(
    lookup: &impl ObservationLookup,
    name: &str,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    lookup
        .find_ev(name)
        .ok_or_else(|| HaresError::Control(format!("unknown EV in field `{field}`")))
}

/// Resolves the bare `ev_connected` / `ev_connected_soc` alias to the
/// dwelling's sole EV. Multiple EVs stay a hard ambiguity error under every
/// [`MissingFieldPolicy`]; zero EVs follow `policy`.
fn resolve_single_ev_alias<'a>(
    lookup: &impl ObservationLookup,
    field: &str,
    policy: MissingFieldPolicy,
    unit: hares_types::Unit,
    make: impl FnOnce(EquipmentId, usize) -> ObservationKind<&'a str>,
) -> Result<ObservationKind<&'a str>, HaresError> {
    match lookup.single_ev() {
        Ok((id, position)) => Ok(make(id, position)),
        Err(0) => missing_or_binding(
            policy,
            unit,
            MissingObservation::Nan,
            Err(HaresError::Control(format!(
                "field `{field}` alias requires an EV, but the dwelling has none"
            ))),
        ),
        Err(count) => Err(HaresError::Control(format!(
            "field `{field}` alias is ambiguous: the dwelling has {count} EVs; \
             use the `{field}[Name]` form"
        ))),
    }
}

/// Resolves an end-use bracket name to its position in
/// [`hares_types::EndUse::STANDARD_END_USES`], rejecting an unknown name at
/// plan build.
fn end_use_position(name: &str, field: &str) -> Result<usize, HaresError> {
    EndUse::standard_index_from_str(name).ok_or_else(|| {
        HaresError::Control(format!(
            "unknown end use `{name}` in field `{field}`; expected a standard end use key"
        ))
    })
}

/// The throttled resolution warning, raised once per run at plan build:
/// the resolution moved from every step to the plan, and so did the
/// diagnostic, and the gates are the run's own [`ObservationWarnOnce`]
/// state, not process statics — a fresh run's plan build warns again.
fn warn_actor_resolution(
    warned: &mut ObservationWarnOnce,
    dot: bool,
    field: &str,
    key: Option<&str>,
) {
    let already = if dot {
        &mut warned.dot
    } else {
        &mut warned.bare
    };
    if !*already {
        *already = true;
        match key {
            Some(key) => tracing::warn!(
                field = field,
                actor_telemetry_key = key,
                "resolving observation field via actor_telemetry (throttled to once per run)"
            ),
            None => tracing::warn!(
                field = field,
                "resolving observation field via actor_telemetry (bare name, throttled to once per run)"
            ),
        }
    }
}

/// One-shot telemetry executor: resolves and reads `fields` directly against
/// `telemetry` without building a throwaway [`ObservationPlan`], sharing the
/// exact resolver and reader used by [`ObservationPlan`].
pub(crate) fn telemetry_observe_fields(
    telemetry: &DwellingTelemetry,
    fields: &[&str],
    warned: &mut ObservationWarnOnce,
) -> Result<Vec<f64>, HaresError> {
    if !telemetry.initialized {
        return Ok(vec![f64::NAN; fields.len()]);
    }
    let diagnostics_valid = telemetry.diagnostics_valid;
    let mut out = Vec::with_capacity(fields.len());
    for &field in fields {
        let kind = resolve_field(field, telemetry, warned, MissingFieldPolicy::Error)?;
        let value = if kind.is_step_derived() && !diagnostics_valid {
            f64::NAN
        } else {
            telemetry_read_kind(telemetry, &kind, field, None)?
        };
        out.push(value);
    }
    Ok(out)
}

/// The telemetry executor: fills `out` from the snapshot the telemetry
/// already is.
#[cfg(test)]
pub(crate) fn telemetry_observe_into(
    telemetry: &DwellingTelemetry,
    plan: &ObservationPlan,
    out: &mut [f64],
) -> Result<(), HaresError> {
    if out.len() != plan.len() {
        return Err(HaresError::Control(format!(
            "the observation buffer holds {} slots for {} planned fields",
            out.len(),
            plan.len()
        )));
    }
    if !telemetry.initialized {
        out.fill(f64::NAN);
        return Ok(());
    }
    let diagnostics_valid = telemetry.diagnostics_valid;
    for (slot, source) in out.iter_mut().zip(plan.sources()) {
        *slot = if source.kind.is_step_derived() && !diagnostics_valid {
            f64::NAN
        } else {
            telemetry_read_kind(
                telemetry,
                &source.kind,
                source.field.as_str(),
                Some(plan.actor_order()),
            )?
        };
    }
    Ok(())
}

fn telemetry_read_kind<S: AsRef<str>>(
    telemetry: &DwellingTelemetry,
    kind: &ObservationKind<S>,
    field: &str,
    actor_order: Option<&[String]>,
) -> Result<f64, HaresError> {
    Ok(match kind {
        ObservationKind::OutdoorTemp => telemetry.outdoor_temp_c,
        ObservationKind::OutdoorHumidityRatio => telemetry.outdoor_humidity_ratio,
        ObservationKind::TotalPowerW => telemetry.total_power_w,
        ObservationKind::ReactivePowerVar => telemetry.reactive_power_var,
        ObservationKind::PanelHeadroomW => telemetry.panel_headroom_w,
        ObservationKind::PanelHeadroomVa => telemetry.panel_headroom_va,
        ObservationKind::GridInterchangeW => telemetry.grid_interchange_w,
        ObservationKind::Islanded => telemetry.islanded as u8 as f64,
        ObservationKind::DrNonAddressableSignals => telemetry.dr_non_addressable_signals,
        ObservationKind::RemoteDrAddressable { position, .. } => telemetry
            .equipment_remote_dr_addressable
            .get(*position)
            .copied()
            .unwrap_or(f64::NAN),
        ObservationKind::BusVoltagePu => telemetry.bus_voltage_pu,
        ObservationKind::GridFrequencyHz => telemetry.grid_frequency_hz,
        ObservationKind::NominalFrequencyHz => telemetry.nominal_frequency_hz,
        ObservationKind::ZoneTemperature { position, .. } => {
            telemetry.zone_temperatures_c[*position]
        }
        ObservationKind::SetpointHeat { position, .. } => telemetry.setpoint_heat_c[*position],
        ObservationKind::SetpointCool { position, .. } => telemetry.setpoint_cool_c[*position],
        ObservationKind::ZoneEnergyBalance { position, .. } => {
            telemetry.energy_balance_residuals[*position]
        }
        ObservationKind::EquipmentSoc { position, .. } => telemetry.equipment_soc[*position],
        ObservationKind::EquipmentPower { position, .. } => telemetry.equipment_power_w[*position],
        ObservationKind::GasPowerW => telemetry.gas_power_w,
        ObservationKind::ConditionedLivingAirTempC => {
            telemetry.conditioned_living_air_temp_c.unwrap_or(f64::NAN)
        }
        ObservationKind::MassNodeTemp { position, .. } => {
            telemetry.mass_node_temperatures[*position].1
        }
        ObservationKind::AuxStripFrac => telemetry.aux_strip_frac.unwrap_or(f64::NAN),
        ObservationKind::EvConnected { position, .. } => telemetry
            .equipment_ev_connected
            .get(*position)
            .copied()
            .flatten()
            .unwrap_or(f64::NAN),
        ObservationKind::EvConnectedSoc { position, .. } => telemetry
            .equipment_ev_connected_soc
            .get(*position)
            .copied()
            .flatten()
            .unwrap_or(f64::NAN),
        ObservationKind::EndUseElectric { position } => telemetry.end_use_electric_w[*position],
        ObservationKind::EndUseFuel { position } => telemetry.end_use_fuel_w[*position],
        ObservationKind::HeatFlow { position, .. } => telemetry.heat_flow_w[*position],
        ObservationKind::TimeSin => time_feature(telemetry, false),
        ObservationKind::TimeCos => time_feature(telemetry, true),
        ObservationKind::ScheduleRow => telemetry.schedule_row.map_or(f64::NAN, |row| row as f64),
        ObservationKind::OccupantsPresent => telemetry.occupants_present,
        ObservationKind::ClockHour => fractional_hour(&telemetry.current_time),
        ObservationKind::ClockDay => telemetry.current_time.ordinal() as f64,
        ObservationKind::ClockStep => telemetry.timestep_index as f64,
        ObservationKind::ActorDot { actor, channel } => {
            // allowed: actor_telemetry keys are user-defined strings, not
            // static tk:: constants; the plan froze the field's own
            // spelling at build.
            match telemetry
                .actor_telemetry
                .get(actor.as_ref())
                .and_then(|channels| channels.get(channel.as_ref()))
            {
                Some(&value) => value,
                // The dot resolution missed at read time (the actor's
                // published channel set moved under the plan): the bare
                // search of the whole field, as the string walk fell
                // through.
                None => bare_actor_value(telemetry, field, field, actor_order)?,
            }
        }
        ObservationKind::ActorBare { channel } => {
            bare_actor_value(telemetry, channel.as_ref(), field, actor_order)?
        }
        ObservationKind::Missing { fill, .. } => fill.value(),
    })
}

/// The bare-name fallback: the first actor in sorted-name order whose
/// published telemetry holds the channel. A dot resolution whose channel went
/// missing lands here, as the string walk's did.
fn bare_actor_value(
    telemetry: &DwellingTelemetry,
    channel: &str,
    field: &str,
    actor_order: Option<&[String]>,
) -> Result<f64, HaresError> {
    match actor_order {
        Some(order) => {
            for actor_name in order {
                // allowed: actor_telemetry keys are user-defined strings, not
                // static tk:: constants; the plan froze the channel's own
                // spelling at build.
                if let Some(channels) = telemetry.actor_telemetry.get(actor_name)
                    && let Some(&value) = channels.get(channel)
                {
                    return Ok(value);
                }
            }
        }
        None => {
            for channels in telemetry.actor_telemetry.values() {
                if let Some(&value) = channels.get(channel) {
                    return Ok(value);
                }
            }
        }
    }
    Err(HaresError::Control(format!(
        "unknown telemetry field key `{field}`"
    )))
}

/// The fractional local hour `[0, 24)` of the step's wall-clock time: the
/// hour, minute and second components' one sum, shared by the
/// `time_sin`/`time_cos` phase and the `clock_hour` field.
pub(crate) fn fractional_hour(t: &chrono::DateTime<chrono::FixedOffset>) -> f64 {
    use chrono::Timelike;
    t.hour() as f64 + t.minute() as f64 / 60.0 + t.second() as f64 / 3600.0
}

/// The `time_sin` / `time_cos` feature: the fractional hour's phase around
/// the day, in the same arithmetic the string walk used.
fn time_feature(telemetry: &DwellingTelemetry, cos: bool) -> f64 {
    let fhour = fractional_hour(&telemetry.current_time);
    let phase = 2.0 * std::f64::consts::PI * fhour / 24.0;
    if cos {
        libm::cos(phase)
    } else {
        libm::sin(phase)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AS_ASSEMBLED_THERMAL_EPOCH, FieldBinding, HEAT_FLOW_CHANNEL_COUNT, HeatFlowChannel,
        MissingFieldPolicy, ObservationKind, ObservationPlan, ObservationSource,
        ObservationSurface, ObservationWarnOnce, parse_canonical_node_id, resolve_field,
    };
    use hares_envelope::NodeId;
    use hares_types::{EquipmentId, HaresError, Unit, ZoneId};

    #[test]
    fn canonical_node_id_parser_matches_decimal_formatting_exactly() {
        for value in [0_u32, 1, 9, 10, 42, 65_535, 100_000, u32::MAX] {
            let formatted = value.to_string();
            assert_eq!(
                parse_canonical_node_id(&formatted),
                Some(NodeId(value)),
                "canonical decimal '{formatted}' must parse"
            );
        }
        for rejected in [
            "",
            "00",
            "01",
            "012",
            "+1",
            "-1",
            " 1",
            "1 ",
            "4294967296",
            "1_000",
            "abc",
        ] {
            assert_eq!(
                parse_canonical_node_id(rejected),
                None,
                "non-canonical spelling '{rejected}' must be rejected"
            );
        }
    }

    #[test]
    fn dr_non_addressable_and_remote_dr_fields_resolve_with_their_units() {
        let surface = ObservationSurface {
            zone_names: Vec::new(),
            equipment: vec![("Unit", EquipmentId(7))],
            ev_equipment: Vec::new(),
            mass_nodes: &[],
            actors: Vec::new(),
        };
        let mut warned = ObservationWarnOnce::default();

        let kind = resolve_field(
            "dr_non_addressable_signals",
            &surface,
            &mut warned,
            MissingFieldPolicy::Error,
        )
        .expect("the scalar count channel resolves");
        assert!(matches!(kind, ObservationKind::DrNonAddressableSignals));
        let source = ObservationSource {
            field: "dr_non_addressable_signals".to_string(),
            kind: kind.into_owned(),
        };
        assert_eq!(source.unit(), Unit::Count);

        let kind = resolve_field(
            "remote_dr_addressable[Unit]",
            &surface,
            &mut warned,
            MissingFieldPolicy::Error,
        )
        .expect("the named addressability channel resolves");
        let source = ObservationSource {
            field: "remote_dr_addressable[Unit]".to_string(),
            kind: kind.into_owned(),
        };
        assert!(matches!(
            source.kind,
            ObservationKind::RemoteDrAddressable {
                id: EquipmentId(7),
                position: 0
            }
        ));
        assert_eq!(source.unit(), Unit::Boolean);

        let err = resolve_field(
            "remote_dr_addressable[Missing]",
            &surface,
            &mut warned,
            MissingFieldPolicy::Error,
        )
        .err()
        .expect("an unknown equipment name is rejected");
        assert!(err.to_string().contains("unknown equipment"), "{err}");
    }

    #[test]
    fn heat_flow_channels_align_position_and_values() {
        assert_eq!(HeatFlowChannel::ALL.len(), HEAT_FLOW_CHANNEL_COUNT);
        let gains = hares_envelope::EnvelopeComponentGains {
            window_heat_gain_w: 1.0,
            window_solar_w: 2.0,
            wall_heat_gain_w: 3.0,
            floor_heat_gain_w: 4.0,
            roof_heat_gain_w: 5.0,
            infiltration_w: 6.0,
            ventilation_w: 7.0,
            natural_ventilation_w: 8.0,
            internal_gain_w: 9.0,
            ..Default::default()
        };
        let values = HeatFlowChannel::values(&gains);
        for (idx, channel) in HeatFlowChannel::ALL.iter().copied().enumerate() {
            assert_eq!(channel.position(), idx);
            assert_eq!(values[idx].to_bits(), channel.value(&gains).to_bits());
        }
    }

    /// A surface whose only RC mass node carries id 5, plus one zone and
    /// one piece of equipment, so plans over it can mix channel classes.
    fn surface_with_mass_node() -> ObservationSurface<'static> {
        static MASS_NODES: [(NodeId, usize); 1] = [(NodeId(5), 0)];
        ObservationSurface {
            zone_names: vec![("Indoor", ZoneId(1))],
            equipment: vec![("Battery", EquipmentId(7))],
            ev_equipment: Vec::new(),
            mass_nodes: &MASS_NODES,
            actors: Vec::new(),
        }
    }

    fn plan_over(surface: &ObservationSurface<'_>, fields: &[&str]) -> ObservationPlan {
        let mut warned = ObservationWarnOnce::default();
        ObservationPlan::from_surface(
            surface,
            fields,
            &mut warned,
            MissingFieldPolicy::Error,
            AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("the fields resolve on the surface")
    }

    /// Plans reading only zone, equipment, power, weather and heat-flow
    /// channels bind no mass node: they stamp no thermal epoch and pass
    /// the epoch check at every topology age.
    #[test]
    fn plan_without_mass_node_channels_stays_valid_across_epoch_advances() {
        let surface = ObservationSurface {
            zone_names: vec![("Indoor", ZoneId(1))],
            equipment: vec![("Battery", EquipmentId(7))],
            ev_equipment: Vec::new(),
            mass_nodes: &[],
            actors: Vec::new(),
        };
        let plan = plan_over(
            &surface,
            &[
                "zone_temp[Indoor]",
                "setpoint_heat[Indoor]",
                "equipment_power[Battery]",
                "total_power_w",
                "outdoor_temp",
                "heat_flow[wall]",
                "time_sin",
            ],
        );
        assert!(!plan.binds_mass_node_temp());
        assert_eq!(plan.required_thermal_epoch(), None);
        for current in [0_u64, 1, 42] {
            plan.check_thermal_epoch(current)
                .expect("a plan without mass-node bindings is epoch-independent");
        }
        // Deliberately restamping a mass-free plan still stamps nothing:
        // there is no binding an envelope patch could invalidate.
        let restamped = plan.with_thermal_epoch(9);
        assert_eq!(restamped.required_thermal_epoch(), None);
    }

    /// A plan binding at least one `mass_node_temp[...]` channel, alone or
    /// mixed with other channels, stamps epoch 0 at build and fails closed
    /// once the living topology has advanced past its stamped epoch.
    #[test]
    fn mass_node_plan_stamps_its_epoch_and_fails_closed_on_mismatch() {
        let surface = surface_with_mass_node();
        for fields in [
            ["mass_node_temp[5]"].as_slice(),
            ["zone_temp[Indoor]", "mass_node_temp[5]", "total_power_w"].as_slice(),
        ] {
            let plan = plan_over(&surface, fields);
            assert!(plan.binds_mass_node_temp(), "{fields:?}");
            assert_eq!(plan.required_thermal_epoch(), Some(0), "{fields:?}");
            plan.check_thermal_epoch(0)
                .expect("the plan matches the epoch it was stamped at");

            let err = plan
                .check_thermal_epoch(1)
                .expect_err("a mass-node plan must fail closed once the topology advances");
            assert!(
                matches!(err, HaresError::Control(_)),
                "the mismatch is a control error: {err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("thermal epoch 0") && message.contains("epoch 1"),
                "the error names the required and current epochs: {message}"
            );
        }

        // Deliberate restamping rebinding the plan to the new topology:
        // the restamped epoch is checked, still fail-closed.
        let restamped = plan_over(&surface, &["mass_node_temp[5]"]).with_thermal_epoch(42);
        assert_eq!(restamped.required_thermal_epoch(), Some(42));
        restamped
            .check_thermal_epoch(42)
            .expect("the restamped epoch matches");
        let err = restamped
            .check_thermal_epoch(0)
            .expect_err("an older topology must still fail the restamped plan");
        assert!(
            err.to_string().contains("thermal epoch 42"),
            "the error names the restamped epoch: {err}"
        );
    }

    /// The constructor requires a caller-supplied epoch and stamps that
    /// value on mass-node-binding plans, so a caller cannot silently inherit
    /// an as-assembled epoch for a plan rebuilt after a patch.
    #[test]
    fn mass_node_plan_stamps_the_constructor_supplied_epoch() {
        let surface = surface_with_mass_node();
        let mut warned = ObservationWarnOnce::default();
        let plan = ObservationPlan::from_surface(
            &surface,
            &["mass_node_temp[5]"],
            &mut warned,
            MissingFieldPolicy::Error,
            17,
        )
        .expect("the mass-node field resolves");
        assert_eq!(plan.required_thermal_epoch(), Some(17));
        plan.check_thermal_epoch(17)
            .expect("the supplied epoch matches");
        let err = plan
            .check_thermal_epoch(AS_ASSEMBLED_THERMAL_EPOCH)
            .expect_err("the as-assembled epoch is stale for a rebuilt plan");
        assert!(err.to_string().contains("thermal epoch 17"), "{err}");
    }

    /// Under `MissingFieldPolicy::NaN` a mass-node field whose node the
    /// dwelling does not carry resolves to `Missing`: it binds no mass
    /// node on that dwelling, so it must stamp no thermal epoch and pass
    /// the check at any epoch.
    #[test]
    fn missing_mass_node_field_binds_no_thermal_epoch() {
        let surface = surface_with_mass_node();
        let mut warned = ObservationWarnOnce::default();
        let plan = ObservationPlan::from_surface(
            &surface,
            &["mass_node_temp[999]"],
            &mut warned,
            MissingFieldPolicy::NaN,
            AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("the absent node resolves to the placeholder under the NaN policy");
        assert_eq!(
            plan.field_bindings().collect::<Vec<_>>(),
            vec![FieldBinding::Missing],
            "the absent node took the placeholder"
        );
        assert!(!plan.binds_mass_node_temp());
        assert_eq!(plan.required_thermal_epoch(), None);
        plan.check_thermal_epoch(999)
            .expect("a placeholder-resolved mass field is epoch-independent");
        let restamped = plan.with_thermal_epoch(3);
        assert_eq!(restamped.required_thermal_epoch(), None);
    }
}
