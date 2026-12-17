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

use std::collections::{BTreeMap, HashMap};

use chrono::Datelike;

use hares_types::{EquipmentId, HaresError, ZoneId, normalize_ascii};

use crate::telemetry::{DwellingTelemetry, ObservationWarnOnce};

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
    pub(crate) const ALL: &[Self] = &[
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

    /// The pathway's stable field label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::WindowConduction => "window_conduction",
            Self::WindowSolar => "window_solar",
            Self::Wall => "wall",
            Self::Floor => "floor",
            Self::Roof => "roof",
            Self::Infiltration => "infiltration",
            Self::Ventilation => "ventilation",
            Self::NaturalVentilation => "natural_ventilation",
            Self::InternalGains => "internal_gains",
        }
    }

    /// The pathway whose label is `label`, or `None` for an unknown one.
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|channel| channel.label() == label)
    }

    /// The pathway's position in [`Self::ALL`], the index
    /// `DwellingTelemetry::heat_flow_w` stores it at.
    pub(crate) fn position(self) -> usize {
        Self::ALL
            .iter()
            .position(|channel| *channel == self)
            .expect("every heat-flow channel is listed in HeatFlowChannel::ALL")
    }

    /// The pathway's heat flow (W) this step.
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
}

/// One resolved observation field.
pub(crate) struct ObservationSource {
    /// The field's own spelling, for the executor's error messages.
    pub(crate) field: String,
    pub(crate) kind: ObservationKind,
}

impl ObservationSource {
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
            ObservationKind::ReactivePowerVar => hares_types::Unit::VoltAmpereReactive,
            ObservationKind::Islanded | ObservationKind::EvConnected { .. } => {
                hares_types::Unit::Boolean
            }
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
            ObservationKind::OccupantsPresent | ObservationKind::ClockStep => {
                hares_types::Unit::Count
            }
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
/// ([`Self::Error`]); a fleet batch plan resolves it to a
/// [`ObservationKind::Missing`] source so one dwelling's absent channel
/// does not fail the whole batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingFieldPolicy {
    /// Refuse the field at plan build, naming it.
    Error,
    /// Resolve the field to [`ObservationKind::Missing`] with its fill.
    ///
    /// No production plan selects it yet: the planned fleet batch plan is
    /// its first caller, so the production build expects it dead and the
    /// expectation retires the moment one selects it. The plan tests build
    /// it directly, which is why the expectation is scoped to non-test
    /// builds.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "planned seam: the fleet batch plan is the first caller to select the lenient policy"
        )
    )]
    NaN,
}

/// The placeholder a [`ObservationKind::Missing`] source writes: a missing
/// power or energy channel carries no flow ([`Self::Zero`]); every other
/// missing channel's value is unknown ([`Self::Nan`]).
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

/// Where one field's value comes from, resolved at plan build.
pub(crate) enum ObservationKind {
    OutdoorTemp,
    OutdoorHumidityRatio,
    TotalPowerW,
    ReactivePowerVar,
    GridInterchangeW,
    Islanded,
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
        actor: String,
        channel: String,
    },
    /// A bare name resolved against the actors in sorted-name order.
    ActorBare {
        channel: String,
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

impl ObservationKind {
    /// Whether the field reads transient or port state that is only valid
    /// after a completed step: `gas_power_w`, `aux_strip_frac`, the
    /// per-end-use rollups and the envelope heat flows. The executors gate
    /// these to `NaN` while the dwelling's step diagnostics are invalid, so
    /// a restored run never reports a plausible stale zero.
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

/// The names a plan resolves against: the zone names in the sorted-zone-id
/// order the telemetry reports (each with its id), the equipment names in
/// dwelling order (each with its never-reused id), the EV equipment among
/// them (name, id, dwelling position), the non-air RC mass node ids, and
/// the actors' published channels in the sorted-name order the telemetry
/// map reports.
pub(crate) struct ObservationSurface {
    pub zone_names: Vec<(String, ZoneId)>,
    pub equipment: Vec<(String, EquipmentId)>,
    /// The EV equipment, in dwelling order: name, id and dwelling position.
    pub ev_equipment: Vec<(String, EquipmentId, usize)>,
    /// The non-air RC mass node ids, sorted ascending, by decimal spelling.
    pub mass_nodes: Vec<(String, hares_envelope::NodeId)>,
    pub actors: Vec<(String, Vec<String>)>,
}

/// The frozen per-step observation layout: every field's typed source,
/// resolved once.
pub struct ObservationPlan {
    sources: Vec<ObservationSource>,
    /// The actor names in the sorted-name order the bare-name fallback
    /// searches.
    actor_order: Vec<String>,
}

impl ObservationPlan {
    /// Resolves every field against a telemetry snapshot's own names: the
    /// zone vectors are already in the sorted-zone-id order, and the zone
    /// ids play no part in the snapshot executor.
    pub(crate) fn from_telemetry(
        telemetry: &DwellingTelemetry,
        fields: &[&str],
        warned: &mut ObservationWarnOnce,
        policy: MissingFieldPolicy,
    ) -> Result<Self, HaresError> {
        let surface = telemetry.observation_surface();
        Self::from_surface(&surface, fields, warned, policy)
    }

    /// Resolves every field against the surface, failing on the first
    /// unknown field and naming it. The resolution order and error
    /// messages are `to_observation_vec`'s, so a field the plan rejects,
    /// today's string walk rejects too, and vice versa. `warned` is the
    /// run's own [`ObservationWarnOnce`] state: the actor-telemetry
    /// fallback resolutions consume it, so each warns once per run.
    pub(crate) fn from_surface(
        surface: &ObservationSurface,
        fields: &[&str],
        warned: &mut ObservationWarnOnce,
        policy: MissingFieldPolicy,
    ) -> Result<Self, HaresError> {
        let zone_positions: HashMap<String, usize> = surface
            .zone_names
            .iter()
            .enumerate()
            .map(|(idx, (name, _))| (normalize_ascii(name), idx))
            .collect();
        let equip_positions: HashMap<String, (usize, EquipmentId)> = surface
            .equipment
            .iter()
            .enumerate()
            .map(|(idx, (name, id))| (normalize_ascii(name), (idx, *id)))
            .collect();
        let ev_positions: HashMap<String, (usize, EquipmentId)> = surface
            .ev_equipment
            .iter()
            .map(|(name, id, position)| (normalize_ascii(name), (*position, *id)))
            .collect();
        let mass_node_positions: HashMap<String, (usize, hares_envelope::NodeId)> = surface
            .mass_nodes
            .iter()
            .enumerate()
            .map(|(idx, (name, id))| (name.clone(), (idx, *id)))
            .collect();
        let actor_channels: BTreeMap<&str, &Vec<String>> = surface
            .actors
            .iter()
            .map(|(name, channels)| (name.as_str(), channels))
            .collect();

        let mut sources = Vec::with_capacity(fields.len());
        for &field in fields {
            let kind = resolve_field(
                field,
                surface,
                &zone_positions,
                &equip_positions,
                &ev_positions,
                &mass_node_positions,
                &actor_channels,
                warned,
                policy,
            )?;
            sources.push(ObservationSource {
                field: field.to_string(),
                kind,
            });
        }
        let actor_order = surface
            .actors
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Self {
            sources,
            actor_order,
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
}

/// Resolves one field, in `to_observation_vec`'s order.
#[allow(clippy::too_many_arguments)]
fn resolve_field(
    field: &str,
    surface: &ObservationSurface,
    zone_positions: &HashMap<String, usize>,
    equip_positions: &HashMap<String, (usize, EquipmentId)>,
    ev_positions: &HashMap<String, (usize, EquipmentId)>,
    mass_node_positions: &HashMap<String, (usize, hares_envelope::NodeId)>,
    actor_channels: &BTreeMap<&str, &Vec<String>>,
    warned: &mut ObservationWarnOnce,
    policy: MissingFieldPolicy,
) -> Result<ObservationKind, HaresError> {
    // The outdoor temperature's two spellings: the plan's canonical key
    // and the telemetry dict's `outdoor_temp_c`, which the bounds table
    // and the step dicts both carry. One resolution, the same value.
    if field == "outdoor_temp" || field == "outdoor_temp_c" {
        return Ok(ObservationKind::OutdoorTemp);
    }
    if field == "outdoor_humidity_ratio" {
        return Ok(ObservationKind::OutdoorHumidityRatio);
    }
    if field == "total_power_w" {
        return Ok(ObservationKind::TotalPowerW);
    }
    if field == "reactive_power_var" {
        return Ok(ObservationKind::ReactivePowerVar);
    }
    if field == "grid_interchange_w" {
        return Ok(ObservationKind::GridInterchangeW);
    }
    if field == "islanded" {
        return Ok(ObservationKind::Islanded);
    }
    if field == "bus_voltage_pu" {
        return Ok(ObservationKind::BusVoltagePu);
    }
    if field == "grid_frequency_hz" {
        return Ok(ObservationKind::GridFrequencyHz);
    }
    if field == "nominal_frequency_hz" {
        return Ok(ObservationKind::NominalFrequencyHz);
    }
    if field == "gas_power_w" {
        return Ok(ObservationKind::GasPowerW);
    }
    if field == "conditioned_living_air_temp_c" {
        return Ok(ObservationKind::ConditionedLivingAirTempC);
    }
    if field == "aux_strip_frac" {
        return Ok(ObservationKind::AuxStripFrac);
    }

    let zone_bracket = |prefix: &str| -> Option<Result<(ZoneId, usize), HaresError>> {
        bracket_name(field, prefix).map(|name| {
            zone_position(&normalize_ascii(name), zone_positions, field)
                .map(|position| (surface.zone_names[position].1, position))
        })
    };
    if let Some(name) = bracket_name(field, "zone_temp") {
        let resolved =
            zone_position(&normalize_ascii(name), zone_positions, field).map(|position| {
                ObservationKind::ZoneTemperature {
                    id: surface.zone_names[position].1,
                    position,
                }
            });
        return missing_or_binding(
            policy,
            hares_types::Unit::Celsius,
            MissingObservation::Nan,
            resolved,
        );
    }
    if let Some(resolved) = zone_bracket("setpoint_heat") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Celsius,
            MissingObservation::Nan,
            resolved.map(|(id, position)| ObservationKind::SetpointHeat { id, position }),
        );
    }
    if let Some(resolved) = zone_bracket("setpoint_cool") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Celsius,
            MissingObservation::Nan,
            resolved.map(|(id, position)| ObservationKind::SetpointCool { id, position }),
        );
    }
    if let Some(resolved) = zone_bracket("zone_energy_balance") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Watt,
            MissingObservation::Zero,
            resolved.map(|(id, position)| ObservationKind::ZoneEnergyBalance { id, position }),
        );
    }
    if let Some(name) = bracket_name(field, "equipment_soc") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Fraction,
            MissingObservation::Nan,
            equip_binding(&normalize_ascii(name), equip_positions, field)
                .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
        );
    }
    if let Some(name) = bracket_name(field, "equipment_power") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Watt,
            MissingObservation::Zero,
            equip_binding(&normalize_ascii(name), equip_positions, field)
                .map(|(id, position)| ObservationKind::EquipmentPower { id, position }),
        );
    }
    if let Some(name) = bracket_name(field, "mass_node_temp") {
        let resolved = mass_node_positions
            .get(name)
            .copied()
            .map(|(position, id)| ObservationKind::MassNodeTemp { id, position })
            .ok_or_else(|| HaresError::Control(format!("unknown RC mass node in field `{field}`")));
        return missing_or_binding(
            policy,
            hares_types::Unit::Celsius,
            MissingObservation::Nan,
            resolved,
        );
    }
    if let Some(name) = bracket_name(field, "ev_connected") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Boolean,
            MissingObservation::Nan,
            ev_binding(&normalize_ascii(name), ev_positions, field)
                .map(|(id, position)| ObservationKind::EvConnected { id, position }),
        );
    }
    if let Some(name) = bracket_name(field, "ev_connected_soc") {
        return missing_or_binding(
            policy,
            hares_types::Unit::Fraction,
            MissingObservation::Nan,
            ev_binding(&normalize_ascii(name), ev_positions, field)
                .map(|(id, position)| ObservationKind::EvConnectedSoc { id, position }),
        );
    }
    if let Some(name) = bracket_name(field, "end_use_electric_w") {
        return end_use_position(name, field)
            .map(|position| ObservationKind::EndUseElectric { position });
    }
    if let Some(name) = bracket_name(field, "end_use_fuel_w") {
        return end_use_position(name, field)
            .map(|position| ObservationKind::EndUseFuel { position });
    }
    if let Some(name) = bracket_name(field, "heat_flow") {
        return HeatFlowChannel::from_label(name)
            .map(|channel| ObservationKind::HeatFlow {
                channel,
                position: channel.position(),
            })
            .ok_or_else(|| {
                HaresError::Control(format!("unknown heat-flow pathway in field `{field}`"))
            });
    }

    // Flat aliases used in architecture docs for single-instance cases.
    if field == "battery_soc" {
        return missing_or_binding(
            policy,
            hares_types::Unit::Fraction,
            MissingObservation::Nan,
            single_instance_alias(equip_positions, "Battery", field)
                .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
        );
    }
    if field == "ev_soc" {
        return missing_or_binding(
            policy,
            hares_types::Unit::Fraction,
            MissingObservation::Nan,
            single_instance_alias(equip_positions, "Electric Vehicle", field)
                .map(|(id, position)| ObservationKind::EquipmentSoc { id, position }),
        );
    }
    // Multiple EVs make a bare connection alias ambiguous, not absent:
    // preserve that error under either policy and require the named form.
    if field == "ev_connected" {
        let binding = single_instance_ev_alias(&surface.ev_equipment, field)
            .map(|(id, position)| ObservationKind::EvConnected { id, position });
        if surface.ev_equipment.len() > 1 {
            return binding;
        }
        return missing_or_binding(
            policy,
            hares_types::Unit::Boolean,
            MissingObservation::Nan,
            binding,
        );
    }
    if field == "ev_connected_soc" {
        let binding = single_instance_ev_alias(&surface.ev_equipment, field)
            .map(|(id, position)| ObservationKind::EvConnectedSoc { id, position });
        if surface.ev_equipment.len() > 1 {
            return binding;
        }
        return missing_or_binding(
            policy,
            hares_types::Unit::Fraction,
            MissingObservation::Nan,
            binding,
        );
    }

    // Temporal encoding: sin/cos of fractional hour for diurnal RL patterns.
    if field == "time_sin" {
        return Ok(ObservationKind::TimeSin);
    }
    if field == "time_cos" {
        return Ok(ObservationKind::TimeCos);
    }

    // The schedule, occupancy and clock fields: the engine's own state at
    // the step, ahead of the actor fallback so these names are never
    // shadowed by an actor channel's.
    if field == "schedule_row" {
        return Ok(ObservationKind::ScheduleRow);
    }
    if field == "occupants_present" {
        return Ok(ObservationKind::OccupantsPresent);
    }
    if field == "clock_hour" {
        return Ok(ObservationKind::ClockHour);
    }
    if field == "clock_day" {
        return Ok(ObservationKind::ClockDay);
    }
    if field == "clock_step" {
        return Ok(ObservationKind::ClockStep);
    }

    // Actor telemetry fallback: dot-separated <actor>.<channel>, then the
    // bare-name search in sorted-name order. A dot field whose channel the
    // actor does not publish falls through to the bare search of the whole
    // field, exactly as the string walk did.
    if let Some((actor_name, channel_name)) = field.split_once('.')
        && let Some(channels) = actor_channels.get(actor_name)
        && channels.iter().any(|c| c == channel_name)
    {
        warn_actor_resolution(warned, true, field, Some(channel_name));
        return Ok(ObservationKind::ActorDot {
            actor: actor_name.to_string(),
            channel: channel_name.to_string(),
        });
    }
    for channels in actor_channels.values() {
        if channels.iter().any(|c| c == field) {
            warn_actor_resolution(warned, false, field, None);
            return Ok(ObservationKind::ActorBare {
                channel: field.to_string(),
            });
        }
    }

    // A renamed observation key's error names its replacement: the
    // run-state commit (B-14 commit 3) renamed the total power's key.
    let renamed = match field {
        "total_power_kw" | "total_electric_kw" | "total_electric_w" => Some("total_power_w"),
        _ => None,
    };
    if let Some(renamed) = renamed {
        return Err(HaresError::Control(format!(
            "unknown telemetry field key `{field}`: the key is `{renamed}` now, \
             and its value is watts (SI)"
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
fn missing_or_binding(
    policy: MissingFieldPolicy,
    unit: hares_types::Unit,
    fill: MissingObservation,
    binding: Result<ObservationKind, HaresError>,
) -> Result<ObservationKind, HaresError> {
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
    name: &str,
    equip_positions: &HashMap<String, (usize, EquipmentId)>,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    equip_positions
        .get(name)
        .copied()
        .ok_or_else(|| HaresError::Control(format!("unknown equipment in field `{field}`")))
        .map(|(position, id)| (id, position))
}

fn zone_position(
    name: &str,
    zone_positions: &HashMap<String, usize>,
    field: &str,
) -> Result<usize, HaresError> {
    zone_positions
        .get(name)
        .copied()
        .ok_or_else(|| HaresError::Control(format!("unknown zone in field `{field}`")))
}

fn bracket_name<'a>(field: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}[");
    field
        .strip_prefix(&prefix)
        .and_then(|tail| tail.strip_suffix(']'))
}

fn single_instance_alias(
    equip_positions: &HashMap<String, (usize, EquipmentId)>,
    canonical_name: &str,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    if let Some(&(position, id)) = equip_positions.get(&normalize_ascii(canonical_name)) {
        return Ok((id, position));
    }
    Err(HaresError::Control(format!(
        "field `{field}` alias requires `{canonical_name}` equipment"
    )))
}

/// Resolves an `ev_connected[Name]` / `ev_connected_soc[Name]` bracket name
/// against the dwelling's EV equipment, so a non-EV name is rejected at plan
/// build rather than read as a silent zero.
fn ev_binding(
    name: &str,
    ev_positions: &HashMap<String, (usize, EquipmentId)>,
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    ev_positions
        .get(name)
        .copied()
        .map(|(position, id)| (id, position))
        .ok_or_else(|| HaresError::Control(format!("unknown EV in field `{field}`")))
}

/// Resolves the bare `ev_connected` / `ev_connected_soc` alias to the
/// dwelling's sole EV. A dwelling with no EV or more than one is a typed
/// error: the caller must use the `[Name]` form to disambiguate.
fn single_instance_ev_alias(
    ev_equipment: &[(String, EquipmentId, usize)],
    field: &str,
) -> Result<(EquipmentId, usize), HaresError> {
    match ev_equipment {
        [(_, id, position)] => Ok((*id, *position)),
        [] => Err(HaresError::Control(format!(
            "field `{field}` alias requires an EV, but the dwelling has none"
        ))),
        _ => Err(HaresError::Control(format!(
            "field `{field}` alias is ambiguous: the dwelling has {} EVs; \
             use the `{field}[Name]` form",
            ev_equipment.len()
        ))),
    }
}

/// Resolves an end-use bracket name to its position in
/// [`hares_types::EndUse::STANDARD_END_USES`], rejecting an unknown name at
/// plan build.
fn end_use_position(name: &str, field: &str) -> Result<usize, HaresError> {
    hares_types::EndUse::STANDARD_END_USES
        .iter()
        .position(|end_use| end_use.as_str() == name)
        .ok_or_else(|| {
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

/// The telemetry executor: fills `out` from the snapshot the telemetry
/// already is. `to_observation_vec` is a thin wrapper over this.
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
        let value = telemetry_read(telemetry, source, plan)?;
        *slot = if source.kind.is_step_derived() && !diagnostics_valid {
            f64::NAN
        } else {
            value
        };
    }
    Ok(())
}

fn telemetry_read(
    telemetry: &DwellingTelemetry,
    source: &ObservationSource,
    plan: &ObservationPlan,
) -> Result<f64, HaresError> {
    let field = source.field.as_str();
    Ok(match &source.kind {
        ObservationKind::OutdoorTemp => telemetry.outdoor_temp_c,
        ObservationKind::OutdoorHumidityRatio => telemetry.outdoor_humidity_ratio,
        ObservationKind::TotalPowerW => telemetry.total_power_w,
        ObservationKind::ReactivePowerVar => telemetry.reactive_power_var,
        ObservationKind::GridInterchangeW => telemetry.grid_interchange_w,
        ObservationKind::Islanded => telemetry.islanded as u8 as f64,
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
                .get(actor)
                .and_then(|channels| channels.get(channel))
            {
                Some(&value) => value,
                // The dot resolution missed at read time (the actor's
                // published channel set moved under the plan): the bare
                // search of the whole field, as the string walk fell
                // through.
                None => bare_actor_value(telemetry, field, field, plan)?,
            }
        }
        ObservationKind::ActorBare { channel } => {
            bare_actor_value(telemetry, channel, field, plan)?
        }
        ObservationKind::Missing { fill, .. } => fill.value(),
    })
}

/// The bare-name fallback: the first actor in the plan's sorted-name order
/// whose published telemetry holds the channel. A dot resolution whose
/// channel went missing lands here, as the string walk's did.
fn bare_actor_value(
    telemetry: &DwellingTelemetry,
    channel: &str,
    field: &str,
    plan: &ObservationPlan,
) -> Result<f64, HaresError> {
    for actor_name in plan.actor_order() {
        // allowed: actor_telemetry keys are user-defined strings, not
        // static tk:: constants; the plan froze the channel's own
        // spelling at build.
        if let Some(channels) = telemetry.actor_telemetry.get(actor_name)
            && let Some(&value) = channels.get(channel)
        {
            return Ok(value);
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
