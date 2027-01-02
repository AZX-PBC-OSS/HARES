//! Equipment descriptor and identifier types.
//!
//! `EquipmentId`, `EquipmentDescriptor`, and capability flags that identify
//! equipment instances across crate boundaries.

use std::borrow::Cow;
use std::fmt;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::ports::{ElectricalAccumulator, PortSlots, ThermalAccumulator};
use crate::warning::Warning;
use crate::{ControlCapabilities, DayFilter, HaresError, ThermalCategory, ZoneId};

/// Stable equipment instance identifier.
#[derive(
    Hash, Eq, PartialEq, Copy, Clone, Debug, Default, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct EquipmentId(pub u32);

/// High-level end-use categories used for routing and reporting.
///
/// Extensible string-based type supporting both standard predefined categories
/// and custom user-defined end uses. Use the constants for standard types
/// (e.g., `EndUse::HVAC_HEATING`) or create custom ones with `EndUse::custom()`.
///
/// # Examples
///
/// ```
/// use hares_types::EndUse;
///
/// // Standard predefined end use
/// let heating = EndUse::HVAC_HEATING;
/// assert_eq!(heating.as_str(), "hvac_heating");
///
/// // Custom user-defined end use
/// let custom = EndUse::custom("heat_pump_water_heater");
/// assert_eq!(custom.as_str(), "heat_pump_water_heater");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EndUse(Cow<'static, str>);

/// Single source of truth for the standard end uses: one table of
/// `(doc comment, CONST_NAME, key, display_name)` rows in canonical
/// append-only order generates the associated constants, the
/// `STANDARD_END_USES` table and its count, the pinned battery and PV
/// index constants, the string-key index lookup, and the display-name
/// round trip. The private discriminant enum turns each row's position
/// into a named value, so no index literal is ever repeated.
macro_rules! define_standard_end_uses {
    ($(( $(#[$docs:meta])* $const_name:ident, $key:literal, $display:literal )),+ $(,)?) => {
        /// Private discriminant enum backing the standard end-use table:
        /// each variant's position is that end use's canonical index.
        #[repr(usize)]
        #[expect(
            non_camel_case_types,
            clippy::upper_case_acronyms,
            reason = "private discriminant enum mirrors the EndUse associated constant names"
        )]
        enum StandardEndUseSlot {
            $($const_name),+
        }

        impl EndUse {
            $(
                $(#[$docs])*
                pub const $const_name: Self = Self::new($key);
            )+

            /// Every standard end use, in the canonical order the per-end-use
            /// observation channels and rollups index by. One source of truth:
            /// [`EndUse::is_standard`], [`EndUse::standard_index`], and the
            /// observation plan all align with this table.
            pub const STANDARD_END_USES: &[EndUse] = &[$(Self::$const_name),+];

            /// The number of standard end uses in [`Self::STANDARD_END_USES`].
            pub const STANDARD_COUNT: usize = Self::STANDARD_END_USES.len();

            /// The index of `EndUse::BATTERY` in [`Self::STANDARD_END_USES`].
            pub const BATTERY_STANDARD_INDEX: usize = StandardEndUseSlot::BATTERY as usize;

            /// The index of `EndUse::PV` in [`Self::STANDARD_END_USES`].
            pub const PV_STANDARD_INDEX: usize = StandardEndUseSlot::PV as usize;

            /// Returns the position of a standard end-use key in
            /// [`Self::STANDARD_END_USES`], or `None` for an unknown key.
            #[inline]
            #[must_use]
            pub fn standard_index_from_str(name: &str) -> Option<usize> {
                match name {
                    $($key => Some(StandardEndUseSlot::$const_name as usize),)+
                    _ => None,
                }
            }

            /// The column-heading display name for this end use
            /// (`"HVAC Heating"` for `EndUse::HVAC_HEATING`). Custom end uses
            /// return their `as_str()` value unmodified.
            #[must_use]
            pub fn display_name(&self) -> &str {
                match self.0.as_ref() {
                    $($key => $display,)+
                    // Custom end uses display as their own key.
                    other => other,
                }
            }

            /// The standard end use whose display name is `name`, the reverse of
            /// [`EndUse::display_name`]. `None` for every name that is not a
            /// standard end use's display name (custom end uses have no display
            /// round trip: their display is their own key, and no standard
            /// display maps to them).
            #[must_use]
            pub fn from_display(name: &str) -> Option<Self> {
                match name {
                    $($display => Some(Self::$const_name),)+
                    _ => None,
                }
            }
        }
    };
}

define_standard_end_uses! {
    (/// Standard HVAC heating end use.
     HVAC_HEATING, "hvac_heating", "HVAC Heating"),
    (/// Standard HVAC cooling end use.
     HVAC_COOLING, "hvac_cooling", "HVAC Cooling"),
    (/// Standard water heating end use.
     WATER_HEATING, "water_heating", "Water Heating"),
    (/// Standard lighting end use.
     LIGHTING, "lighting", "Lighting"),
    (/// Standard plug loads end use.
     PLUG_LOADS, "plug_loads", "Plug Loads"),
    (/// Standard refrigeration end use.
     REFRIGERATION, "refrigeration", "Refrigeration"),
    (/// Standard ventilation end use.
     VENTILATION, "ventilation", "Ventilation"),
    (/// Standard battery storage end use.
     BATTERY, "battery", "Battery"),
    (/// Standard photovoltaic generation end use.
     PV, "pv", "PV"),
    (/// Standard electric vehicle end use.
     EV, "ev", "EV"),
    (/// Standard backup generator end use.
     GENERATOR, "generator", "Generator"),
    (/// Standard cooking end use (gas range, gas grill, stove).
     /// HPXML: Cooking Range (non-ventilation cooking loads).
     COOKING, "cooking", "Cooking"),
    (/// Standard laundry end use (clothes washer + clothes dryer).
     /// HPXML: Clothes Washer, Clothes Dryer.
     LAUNDRY, "laundry", "Laundry"),
    (/// Standard dishwasher end use.
     /// HPXML: Dishwasher.
     DISHWASHER, "dishwasher", "Dishwasher"),
    (/// Standard pool pump end use.
     /// HPXML: Pool Pump.
     POOL_PUMP, "pool_pump", "Pool Pump"),
    (/// Standard pool heater end use.
     /// HPXML: Pool Heater.
     POOL_HEATER, "pool_heater", "Pool Heater"),
    (/// Standard spa/hot-tub pump end use.
     /// HPXML: Hot Tub Pump (spa pump).
     SPA_PUMP, "spa_pump", "Spa Pump"),
    (/// Standard spa/hot-tub heater end use.
     /// HPXML: Hot Tub Heater (spa heater).
     SPA_HEATER, "spa_heater", "Spa Heater"),
    (/// Standard ceiling fan end use.
     /// HPXML: Ceiling Fan (fans distinct from whole-house ventilation).
     CEILING_FAN, "ceiling_fan", "Ceiling Fan"),
    (/// Standard dehumidification end use.
     DEHUMIDIFIER, "dehumidifier", "Dehumidifier"),
    (/// Default fallback/other end use.
     OTHER, "other", "Other"),
}

// Compile-time pins on the published table shape: a deleted end use or a
// battery/PV displacement fails the build here. The owning behavioral test
// pins every row's canonical position, key, and display name.
const _: () = {
    assert!(EndUse::STANDARD_COUNT == 21);
    assert!(EndUse::BATTERY_STANDARD_INDEX == 7);
    assert!(EndUse::PV_STANDARD_INDEX == 8);
};

impl EndUse {
    /// Returns true if this end use represents HVAC equipment.
    ///
    /// HVAC end uses cover space heating, cooling, and dehumidification:
    /// equipment that directly affects zone air temperature and humidity.
    pub fn is_hvac(&self) -> bool {
        *self == Self::HVAC_HEATING || *self == Self::HVAC_COOLING || *self == Self::DEHUMIDIFIER
    }

    /// Creates a new end use from a string.
    #[inline]
    pub const fn new(s: &'static str) -> Self {
        Self(Cow::Borrowed(s))
    }

    /// Creates a custom end use from any string.
    ///
    /// This allows equipment and actors to define their own end use categories
    /// without modifying the core library.
    ///
    /// # Examples
    ///
    /// ```
    /// use hares_types::EndUse;
    ///
    /// let hpwh = EndUse::custom("heat_pump_water_heater");
    /// let ice_storage = EndUse::custom("ice_storage");
    /// ```
    #[inline]
    pub fn custom<S: Into<Cow<'static, str>>>(s: S) -> Self {
        Self(s.into())
    }

    /// Returns the string representation of this end use.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the position of this end use in [`Self::STANDARD_END_USES`], or
    /// `None` for a custom end use.
    #[inline]
    #[must_use]
    pub fn standard_index(&self) -> Option<usize> {
        Self::standard_index_from_str(self.as_str())
    }

    /// Checks if this is a standard predefined end use.
    #[inline]
    pub fn is_standard(&self) -> bool {
        self.standard_index().is_some()
    }

    /// The end uses whose equipment carries the HVAC-or-water-heating
    /// column family: the setpoint, capacity, COP, speed, fan, main-power
    /// and runtime-fraction columns and the HVAC telemetry blocks.
    ///
    /// This is the typed replacement for the retired
    /// `is_hvac_or_wh` name classifier: the family follows the declared
    /// end use, so a name that merely contains "heater" (a pool or spa
    /// heater, whose end use is `POOL_HEATER` or `SPA_HEATER`) is not in
    /// it, and an `Ideal HVAC` (whose name carries no classifier word)
    /// is.
    #[must_use]
    pub fn is_hvac_or_water_heating(&self) -> bool {
        self.is_hvac() || *self == Self::WATER_HEATING
    }

    /// The end uses whose equipment carries the cooling column family
    /// (the SHR and latent-gains columns at verbosity 7).
    #[must_use]
    pub fn is_cooling_family(&self) -> bool {
        *self == Self::HVAC_COOLING || *self == Self::DEHUMIDIFIER
    }
}

impl From<&'static str> for EndUse {
    fn from(s: &'static str) -> Self {
        Self::new(s)
    }
}

/// Typed classification used by reserved group targets to address a set of
/// equipment instances without matching on instance names.
///
/// Equipment declares its group through `Equipment::usage_group`; equipment
/// that belongs to no group (HVAC, storage, generation, protocol bridges)
/// returns `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UsageGroup {
    /// Plug-load equipment: scheduled loads with `EndUse::PLUG_LOADS`.
    PlugLoads,
    /// Appliance loads: event-driven and wet appliances, and scheduled loads
    /// in the refrigeration, cooking, laundry, and dishwasher end uses.
    Appliances,
    /// Domestic hot-water heating equipment.
    WaterHeaters,
}

impl From<String> for EndUse {
    fn from(s: String) -> Self {
        Self::custom(s)
    }
}

/// Ideal capacity mode for HVAC equipment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IdealCapacityMode {
    /// Use ideal capacity when time_res >= 5 min or variable-speed equipment (OCHRE rule).
    #[default]
    Auto,
    /// Force ideal capacity mode regardless of timestep/speed.
    On,
    /// Force dynamic on/off thermostat cycling (duty_cycle = 1.0 when on).
    Off,
}

/// Fuel type consumed by an equipment device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FuelType {
    Electric,
    Gas,
    Propane,
    Oil,
    Wood,
    Coal,
    WoodPellet,
    #[default]
    None,
}

/// Fixed execution stage ordering for equipment updates.
///
/// Stages 1-3 are for equipment; stage 4 (EnvelopeResolution) runs after all
/// equipment and is used by domain solvers (thermal, humidity, electrical, fluid).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecutionStage {
    #[default]
    Independent,
    Electrical,
    Thermal,
    EnvelopeResolution,
}

/// Runtime operating mode reported by equipment.
#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, strum::EnumIter,
)]
pub enum OperatingMode {
    #[default]
    Off = 0,
    Heating = 1,
    Cooling = 2,
    Defrost = 3,
    Standby = 4,
    Charging = 5,
    Discharging = 6,
    HeatingHP = 7,
    HeatingER = 8,
    HeatingHPAndER = 9,
    HeatPumpWH = 10,
    BackupElement = 11,
    On = 12,
}

impl OperatingMode {
    pub fn as_code(&self) -> f64 {
        *self as u8 as f64
    }

    /// Active modes represent equipment that is running - drawing power,
    /// producing thermal output, or moving energy. Off and Standby are excluded.
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Off | Self::Standby)
    }

    /// Heating variants produce positive thermal power. For zoned
    /// equipment this is into-zone delivery; the EV reuses `Heating` for
    /// pack preconditioning - thermal production at the equipment level
    /// with `zone: None` and no zone thermal output - so the into-zone
    /// reading applies only where a zone is attached.
    pub fn is_heating_variant(&self) -> bool {
        matches!(
            self,
            Self::Heating
                | Self::HeatingHP
                | Self::HeatingER
                | Self::HeatingHPAndER
                | Self::HeatPumpWH
                | Self::BackupElement
        )
    }

    /// Cooling variants deliver negative (out-of-zone) thermal power.
    pub fn is_cooling_variant(&self) -> bool {
        matches!(self, Self::Cooling)
    }

    /// Resolve mode ambiguity at the contract boundary for equipment that is
    /// idle or has parasitic loads, using available flow data to pick the
    /// closest semantically-correct variant.
    ///
    /// - `Off` with non-zero flow → best match among `On`, `Heating`, `Cooling`
    ///   depending on the sign and magnitude of `thermal_output_w`.
    /// - Active mode (Heating, Cooling, etc.) with zero flow → `Standby`.
    /// - Otherwise returns `self` unchanged.
    pub fn resolve_idle(self, has_nonzero_flow: bool, thermal_output_w: Option<f64>) -> Self {
        match self {
            Self::Off if has_nonzero_flow => match thermal_output_w {
                Some(t) if t > 0.0 => Self::Heating,
                Some(t) if t < 0.0 => Self::Cooling,
                _ => Self::On,
            },
            m if m.is_active() && !has_nonzero_flow => Self::Standby,
            other => other,
        }
    }
}

impl TryFrom<u8> for OperatingMode {
    type Error = HaresError;

    // Every enum variant must have a corresponding arm in this match.
    // When a new variant is added, update this impl and verify with
    // `all_variants_round_trip_through_tryfrom` in core_output_invariants.rs.
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::Off),
            1 => Ok(Self::Heating),
            2 => Ok(Self::Cooling),
            3 => Ok(Self::Defrost),
            4 => Ok(Self::Standby),
            5 => Ok(Self::Charging),
            6 => Ok(Self::Discharging),
            7 => Ok(Self::HeatingHP),
            8 => Ok(Self::HeatingER),
            9 => Ok(Self::HeatingHPAndER),
            10 => Ok(Self::HeatPumpWH),
            11 => Ok(Self::BackupElement),
            12 => Ok(Self::On),
            _ => Err(HaresError::Equipment(format!(
                "unknown OperatingMode discriminant: {v}"
            ))),
        }
    }
}

/// Custom domain identifier for extension points in the solver.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct DomainId(pub u16);

/// Identifier for a fluid loop.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct LoopId(pub u16);

/// Identifier for protocol-specific integrations.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ProtocolId(pub u16);

/// Working fluid categories used by fluid ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FluidType {
    Water,
    Glycol,
    Refrigerant,
}

/// Lookup table type for battery/EV LUT injection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BatteryLutType {
    ChargingCurve,
    Ocv,
    UNeg,
}

/// Battery cell chemistry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BatteryChemistry {
    Nmc,
    Lfp,
    Nca,
    Lto,
}

impl BatteryChemistry {
    /// Returns a lowercase config key for the equipment config system.
    pub fn as_config_str(&self) -> &'static str {
        match self {
            Self::Nmc => "nmc",
            Self::Lfp => "lfp",
            Self::Nca => "nca",
            Self::Lto => "lto",
        }
    }
}

impl std::str::FromStr for BatteryChemistry {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "nmc" => Ok(Self::Nmc),
            "lfp" => Ok(Self::Lfp),
            "nca" => Ok(Self::Nca),
            "lto" => Ok(Self::Lto),
            _ => Err(format!("invalid BatteryChemistry: {s}")),
        }
    }
}

impl fmt::Display for BatteryChemistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nmc => "NMC",
            Self::Lfp => "LFP",
            Self::Nca => "NCA",
            Self::Lto => "LTO",
        })
    }
}

/// EV charging level (residential L1/L2 only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChargingLevel {
    L1,
    L2,
}

impl std::str::FromStr for ChargingLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "l1" => Ok(Self::L1),
            "l2" => Ok(Self::L2),
            _ => Err(format!("invalid ChargingLevel: {s}")),
        }
    }
}

impl fmt::Display for ChargingLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::L1 => "L1",
            Self::L2 => "L2",
        })
    }
}

/// Electric vehicle powertrain type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VehicleType {
    Bev,
    Phev,
}

impl std::str::FromStr for VehicleType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "bev" => Ok(Self::Bev),
            "phev" => Ok(Self::Phev),
            _ => Err(format!("invalid VehicleType: {s}")),
        }
    }
}

impl fmt::Display for VehicleType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bev => "BEV",
            Self::Phev => "PHEV",
        })
    }
}

/// EV connection state: home charging, away charging, or disconnected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EvConnectionState {
    #[default]
    HomePluggedIn,
    AwayPluggedIn,
    Disconnected,
}

impl std::str::FromStr for EvConnectionState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().replace('_', "").as_str() {
            "homepluggedin" => Ok(Self::HomePluggedIn),
            "awaypluggedin" => Ok(Self::AwayPluggedIn),
            "disconnected" => Ok(Self::Disconnected),
            _ => Err(format!("invalid EvConnectionState: {s}")),
        }
    }
}

impl fmt::Display for EvConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HomePluggedIn => "HomePluggedIn",
            Self::AwayPluggedIn => "AwayPluggedIn",
            Self::Disconnected => "Disconnected",
        })
    }
}

/// Whether the dwelling auto-registers a built-in `EvDriver:<name>` actor for
/// this EV.
///
/// Mirrors `BmsMode::Manual` for the stationary Battery: `Auto` (the default)
/// attaches the vehicle-use simulation (departures, trips, SOC depletion and
/// the charging schedule), while `Manual` leaves the EV actorless so an
/// external controller owns every `ControlSignal`. A `Manual` EV still
/// publishes its nameplate pack preconditioning to any `EvDriver` a caller
/// registers itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EvDriverMode {
    /// Auto-register the built-in `EvDriver:<name>` actor.
    #[default]
    Auto,
    /// Leave the EV actorless; an external controller owns its control.
    Manual,
}

impl std::str::FromStr for EvDriverMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            _ => Err(format!("invalid EvDriverMode: {s}")),
        }
    }
}

impl fmt::Display for EvDriverMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "Auto",
            Self::Manual => "Manual",
        })
    }
}

/// When the EV should plug in at home.
///
/// Parsed from override JSON: unknown fields are rejected so a mistyped
/// key (e.g. `threshod`) cannot silently drop a configured constraint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PlugInPolicy {
    Always,
    LowSoc { threshold: f64 },
}

impl PlugInPolicy {
    /// Validate the `LowSoc` threshold; `Always` carries no values.
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        match self {
            Self::Always => Ok(()),
            Self::LowSoc { threshold } => validate_fraction("LowSoc threshold", *threshold),
        }
    }
}

/// A departure deadline with day-of-week filter and required SoC.
///
/// Deserialized from override JSON nested inside `ChargingStrategy`
/// variants: unknown fields are rejected so a mistyped key cannot silently
/// drop a configured deadline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepartureConstraint {
    pub day_filter: DayFilter,
    /// Minute of day the vehicle must depart; valid range [0, 1439].
    pub departure_minute: u32,
    pub target_soc: f64,
}

impl DepartureConstraint {
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        if self.departure_minute >= 1440 {
            return Err(crate::HaresError::Equipment(format!(
                "departure_minute must be < 1440, got {}",
                self.departure_minute
            )));
        }
        validate_fraction("target_soc", self.target_soc)
    }
}

fn default_charge_buffer_hours() -> f64 {
    2.0
}

/// How the EV resolves conflicts between an external PowerSetpoint and the
/// internal Ready‑By departure deadline.
///
/// Real EVs and smart EVSEs (Tesla scheduled departure, FordPass, Wallbox)
/// default to deadline guarantee: cost optimization yields to departure
/// readiness. VPP and grid‑service deployments may require external authority,
/// where the utility dispatch has absolute control including the risk of a
/// missed departure SOC.
///
/// This is a per‑equipment config‑time setting. It determines the equipment's
/// contract with external controllers (RL agents, HEMS, VPP aggregators,
/// HELICS co‑simulation federates): the equipment advertises whether it will
/// guarantee the departure SOC regardless of external commands, or whether it
/// cedes authority to the external controller.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default, strum::EnumIter,
)]
pub enum ChargingPriority {
    /// BMS deadline enforcement always runs, even when an external
    /// PowerSetpoint is active. When the deadline is urgent, actual power =
    /// `max(bms_required_power, external_setpoint)` - the external setpoint
    /// acts as a soft floor during urgent deadlines, not a hard ceiling.
    /// `PowerLimit` is still applied as a final cap after the max operation.
    ///
    /// This mirrors real‑world smart EVSE behaviour: TOU optimization and
    /// price‑responsive dispatch are honoured when there is ample time, but
    /// the equipment will override cost signals to meet the departure SOC.
    #[default]
    DeadlineGuarantee,

    /// The external controller has absolute authority. The BMS deadline logic
    /// is completely bypassed when a PowerSetpoint is active - the controller
    /// bears sole responsibility for meeting the departure SOC.
    ///
    /// Use this for VPP / grid‑service deployments where the user has
    /// explicitly enrolled in a program that gives the utility dispatch
    /// authority over charging, or for HELICS co‑simulations where an external
    /// federate is the sole charging controller.
    ExternalAuthority,
}

/// Charging strategy governing when and how fast to charge.
///
/// `TouAware` references the TOU rate schedule from the environment/simulation
/// config -- the EV just knows "be TOU-aware" and reads peak periods externally.
/// Parsed from override JSON (`charging_strategy`): unknown fields are
/// rejected so a mistyped key cannot silently drop a configured constraint
/// (several strategies would otherwise silently never charge).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ChargingStrategy {
    Immediate {
        target_soc: f64,
    },
    Nightly {
        off_peak_start_hour: f64,
        off_peak_end_hour: f64,
        target_soc: f64,
    },
    LowSoc {
        threshold: f64,
        target_soc: f64,
    },
    QuickThenWait {
        partial_soc: f64,
    },
    PreDeparture {
        target_soc: f64,
        #[serde(default)]
        departure_schedule: Vec<DepartureConstraint>,
    },
    TouAware {
        target_soc: f64,
        #[serde(default)]
        departure_schedule: Vec<DepartureConstraint>,
        #[serde(default = "default_charge_buffer_hours")]
        charge_buffer_hours: f64,
    },
    SolarSurplus {
        min_charge_rate_w: f64,
        #[serde(default)]
        departure_schedule: Vec<DepartureConstraint>,
    },
    V2H {
        discharge_threshold_soc: f64,
        min_soc: f64,
    },
    V2G {
        min_soc: f64,
        max_export_w: f64,
        price_threshold: f64,
    },
}

impl ChargingStrategy {
    /// Validate all fraction/SoC fields and nested departure constraints.
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        match self {
            Self::Immediate { target_soc }
            | Self::QuickThenWait {
                partial_soc: target_soc,
            } => validate_fraction("target_soc", *target_soc),
            Self::Nightly {
                off_peak_start_hour,
                off_peak_end_hour,
                target_soc,
            } => {
                if !off_peak_start_hour.is_finite()
                    || !off_peak_end_hour.is_finite()
                    || *off_peak_start_hour < 0.0
                    || *off_peak_start_hour >= 24.0
                    || *off_peak_end_hour < 0.0
                    || *off_peak_end_hour >= 24.0
                {
                    return Err(crate::HaresError::Equipment(
                        "off_peak hours must be finite and in [0.0, 24.0)".into(),
                    ));
                }
                validate_fraction("target_soc", *target_soc)
            }
            Self::LowSoc {
                threshold,
                target_soc,
            } => {
                validate_fraction("threshold", *threshold)?;
                validate_fraction("target_soc", *target_soc)
            }
            Self::PreDeparture {
                target_soc,
                departure_schedule,
            } => {
                validate_fraction("target_soc", *target_soc)?;
                for dc in departure_schedule {
                    dc.validate()?;
                }
                Ok(())
            }
            Self::TouAware {
                target_soc,
                departure_schedule,
                charge_buffer_hours,
            } => {
                validate_fraction("target_soc", *target_soc)?;
                if !charge_buffer_hours.is_finite() || *charge_buffer_hours < 0.0 {
                    return Err(crate::HaresError::Equipment(format!(
                        "charge_buffer_hours must be finite and >= 0, got {charge_buffer_hours}"
                    )));
                }
                for dc in departure_schedule {
                    dc.validate()?;
                }
                Ok(())
            }
            Self::SolarSurplus {
                min_charge_rate_w,
                departure_schedule,
            } => {
                if !min_charge_rate_w.is_finite() || *min_charge_rate_w < 0.0 {
                    return Err(crate::HaresError::Equipment(format!(
                        "min_charge_rate_w must be finite and >= 0, got {min_charge_rate_w}"
                    )));
                }
                for dc in departure_schedule {
                    dc.validate()?;
                }
                Ok(())
            }
            Self::V2H {
                discharge_threshold_soc,
                min_soc,
            } => {
                validate_fraction("discharge_threshold_soc", *discharge_threshold_soc)?;
                validate_fraction("min_soc", *min_soc)?;
                if min_soc > discharge_threshold_soc {
                    return Err(crate::HaresError::Equipment(
                        "min_soc must be <= discharge_threshold_soc".into(),
                    ));
                }
                Ok(())
            }
            Self::V2G {
                min_soc,
                max_export_w,
                price_threshold,
            } => {
                validate_fraction("min_soc", *min_soc)?;
                if !max_export_w.is_finite() || *max_export_w < 0.0 {
                    return Err(crate::HaresError::Equipment(format!(
                        "max_export_w must be finite and >= 0, got {max_export_w}"
                    )));
                }
                if !price_threshold.is_finite() {
                    return Err(crate::HaresError::Equipment(
                        "price_threshold must be finite".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Parsed from override JSON (`grid_export_rule`): unknown fields are
/// rejected so a mistyped key cannot silently drop a configured constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub enum GridExportRule {
    SolarOnly,
    #[default]
    Unrestricted,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum StormWatchTrigger {
    ManualEnable,
    WeatherSignal {
        wind_speed_threshold_m_s: f64,
        /// Deactivation threshold; defaults to `wind_speed_threshold_m_s * 0.9`
        /// when zero (backward-compatible). Provides Schmitt-trigger hysteresis
        /// to prevent single-step toggling on noisy wind-speed signals.
        #[serde(default)]
        wind_speed_deactivation_threshold_m_s: f64,
    },
}

impl StormWatchTrigger {
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        match self {
            Self::ManualEnable => Ok(()),
            Self::WeatherSignal {
                wind_speed_threshold_m_s,
                wind_speed_deactivation_threshold_m_s,
            } => {
                if !wind_speed_threshold_m_s.is_finite() || *wind_speed_threshold_m_s < 0.0 {
                    return Err(crate::HaresError::Equipment(format!(
                        "wind_speed_threshold_m_s must be finite and >= 0.0, got {wind_speed_threshold_m_s}"
                    )));
                }
                if !wind_speed_deactivation_threshold_m_s.is_finite()
                    || *wind_speed_deactivation_threshold_m_s < 0.0
                {
                    return Err(crate::HaresError::Equipment(format!(
                        "wind_speed_deactivation_threshold_m_s must be finite and >= 0.0, got {wind_speed_deactivation_threshold_m_s}"
                    )));
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BmsAction {
    Charge { rate_fraction: f64 },
    Discharge { rate_fraction: f64 },
    Idle,
    Hold { target_soc: f64 },
}

impl BmsAction {
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        match self {
            Self::Charge { rate_fraction } | Self::Discharge { rate_fraction } => {
                validate_fraction("rate_fraction", *rate_fraction)
            }
            Self::Hold { target_soc } => validate_fraction("target_soc", *target_soc),
            Self::Idle => Ok(()),
        }
    }
}

/// Day/time range for BMS scheduling (no value/noise payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BmsTimeWindow {
    pub day: DayFilter,
    pub start_minute: u16,
    pub end_minute: u16,
}

impl BmsTimeWindow {
    /// Does this window contain the given day and minute-of-day?
    /// Same semantics as `TimeWindow::contains()`: half-open `[start, end)`,
    /// wraps across midnight when `start > end`.
    pub fn contains(&self, weekday: chrono::Weekday, minute_of_day: u16) -> bool {
        if !self.day.matches(weekday) {
            return false;
        }
        if self.start_minute < self.end_minute {
            minute_of_day >= self.start_minute && minute_of_day < self.end_minute
        } else {
            minute_of_day >= self.start_minute || minute_of_day < self.end_minute
        }
    }

    pub fn validate(&self) -> Result<(), crate::HaresError> {
        if self.start_minute >= 1440 {
            return Err(crate::HaresError::Equipment(format!(
                "start_minute must be < 1440, got {}",
                self.start_minute
            )));
        }
        if self.end_minute > 1440 {
            return Err(crate::HaresError::Equipment(format!(
                "end_minute must be <= 1440, got {}",
                self.end_minute
            )));
        }
        if self.start_minute == self.end_minute {
            return Err(crate::HaresError::Equipment(
                "zero-width window (start_minute == end_minute) is invalid".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BmsScheduleWindow {
    pub time_window: BmsTimeWindow,
    pub action: BmsAction,
}

/// Battery management system operating mode.
/// Configures how the `BatteryManagementActor` dispatches charge/discharge
/// control signals relative to PV production, grid prices, and backup needs.
///
/// Parsed from override JSON (`bms_mode`): unknown fields are rejected so a
/// mistyped key cannot silently drop a configured constraint.
///
/// `validate()` runs at both battery init and actor construction, so a
/// domain-invalid mode is rejected at either boundary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub enum BmsMode {
    SelfConsumption {
        min_soc: f64,
        max_soc: f64,
        solar_only_charging: bool,
        /// Deadband (W) around surplus=0 to prevent charge/discharge toggling.
        /// Surplus must exceed +deadband to enter charge and drop below -deadband
        /// to enter discharge. Default 0.0 preserves prior behaviour.
        #[serde(default)]
        surplus_deadband_w: f64,
    },
    TimeOfUseOptimization {
        reserve_soc: f64,
        charge_threshold_percentile: f64,
        discharge_threshold_percentile: f64,
        solar_only_charging: bool,
        /// Deadband applied around charge/discharge price thresholds to prevent
        /// toggling when the price signal oscillates. Default 0.0.
        #[serde(default)]
        price_deadband: f64,
        /// Minimum number of steps the TOU charge or discharge action must
        /// persist before changing. `None` (or missing in serialisation) falls
        /// back to the actor-level `min_dwell_steps`.
        #[serde(default)]
        min_duration_steps: Option<usize>,
    },
    BackupReserve {
        target_soc: f64,
        charge_from_grid: bool,
        charge_rate_fraction: f64,
        /// Deadband around `target_soc`. Charging starts when `soc < target_soc - deadband`
        /// and stops when `soc > target_soc + deadband`. Default 0.0.
        #[serde(default)]
        soc_deadband: f64,
    },
    DemandResponse {
        base_mode: Box<BmsMode>,
        dr_discharge_rate: f64,
        min_soc_during_dr: f64,
        /// Deactivation multiplier: when DR is active, it stays active until
        /// `current_price < multiplier * daily_avg_price`. Default 0.0 uses the
        /// activation threshold (2.0 * daily_avg_price) for backward compatibility.
        /// Values like 1.8 provide hysteresis: price must rise above 2.0× avg to
        /// activate, then fall below 1.8× avg to deactivate.
        #[serde(default)]
        dr_deactivation_multiplier: f64,
        /// Minimum number of steps the DR discharge action must persist once
        /// activated before deactivating. `None` (or missing in serialisation)
        /// falls back to the actor-level `min_dwell_steps`.
        #[serde(default)]
        min_duration_steps: Option<usize>,
    },
    Scheduled {
        windows: Vec<BmsScheduleWindow>,
    },
    StormWatch {
        target_soc: f64,
        trigger: StormWatchTrigger,
        base_mode: Box<BmsMode>,
        /// Minimum number of steps the storm watch must persist once activated
        /// before deactivating. `None` (or missing in serialisation) falls back
        /// to the actor-level `min_dwell_steps`.
        #[serde(default)]
        min_duration_steps: Option<usize>,
    },
    #[default]
    Manual,
}

impl BmsMode {
    /// Validate all fraction/SoC fields are finite and in `[0.0, 1.0]`.
    pub fn validate(&self) -> Result<(), crate::HaresError> {
        match self {
            Self::SelfConsumption {
                min_soc,
                max_soc,
                surplus_deadband_w,
                ..
            } => {
                validate_fraction("min_soc", *min_soc)?;
                validate_fraction("max_soc", *max_soc)?;
                if min_soc > max_soc {
                    return Err(crate::HaresError::Equipment(
                        "min_soc must be <= max_soc".into(),
                    ));
                }
                validate_finite_non_negative("surplus_deadband_w", *surplus_deadband_w)?;
                Ok(())
            }
            Self::TimeOfUseOptimization {
                reserve_soc,
                charge_threshold_percentile,
                discharge_threshold_percentile,
                price_deadband,
                min_duration_steps,
                ..
            } => {
                validate_fraction("reserve_soc", *reserve_soc)?;
                validate_fraction("charge_threshold_percentile", *charge_threshold_percentile)?;
                validate_fraction(
                    "discharge_threshold_percentile",
                    *discharge_threshold_percentile,
                )?;
                validate_finite_non_negative("price_deadband", *price_deadband)?;
                validate_positive_if_present("min_duration_steps", *min_duration_steps)
            }
            Self::BackupReserve {
                target_soc,
                charge_rate_fraction,
                soc_deadband,
                ..
            } => {
                validate_fraction("target_soc", *target_soc)?;
                validate_fraction("charge_rate_fraction", *charge_rate_fraction)?;
                validate_finite_non_negative("soc_deadband", *soc_deadband)
            }
            Self::DemandResponse {
                base_mode,
                dr_discharge_rate,
                min_soc_during_dr,
                dr_deactivation_multiplier,
                min_duration_steps,
            } => {
                validate_fraction("dr_discharge_rate", *dr_discharge_rate)?;
                validate_fraction("min_soc_during_dr", *min_soc_during_dr)?;
                validate_finite_non_negative(
                    "dr_deactivation_multiplier",
                    *dr_deactivation_multiplier,
                )?;
                validate_positive_if_present("min_duration_steps", *min_duration_steps)?;
                base_mode.validate()
            }
            Self::Scheduled { windows } => {
                for w in windows {
                    w.time_window.validate()?;
                    w.action.validate()?;
                }
                Ok(())
            }
            Self::StormWatch {
                target_soc,
                trigger,
                base_mode,
                min_duration_steps,
            } => {
                validate_fraction("target_soc", *target_soc)?;
                trigger.validate()?;
                validate_positive_if_present("min_duration_steps", *min_duration_steps)?;
                base_mode.validate()
            }
            Self::Manual => Ok(()),
        }
    }
}

fn validate_fraction(name: &str, v: f64) -> Result<(), crate::HaresError> {
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return Err(crate::HaresError::Equipment(format!(
            "{name} must be finite and in [0.0, 1.0], got {v}"
        )));
    }
    Ok(())
}

fn validate_finite_non_negative(name: &str, v: f64) -> Result<(), crate::HaresError> {
    if !v.is_finite() || v < 0.0 {
        return Err(crate::HaresError::Equipment(format!(
            "{name} must be finite and >= 0.0, got {v}"
        )));
    }
    Ok(())
}

fn validate_positive_if_present(name: &str, v: Option<usize>) -> Result<(), crate::HaresError> {
    if let Some(n) = v
        && n == 0
    {
        return Err(crate::HaresError::Equipment(format!(
            "{name} must be > 0 when set, got 0; use None to disable"
        )));
    }
    Ok(())
}

/// Electrical power measurement for equipment output.
///
/// The unit is watts (SI) on every variant, the unit every producer
/// passes and every consumer reads (`net_consumption_w`, the telemetry
/// field `equipment_power_w`): a load that draws 1 kW publishes
/// `Consumption(1000.0)`. All values must be finite and non-negative for
/// Consumption and Generation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ElectricPower {
    /// Net power consumed from the grid (W). Must be >= 0.
    Consumption(f64),
    /// Net power generated/exported to the grid (W). Must be >= 0.
    Generation(f64),
    /// Bidirectional power (W). Positive = consuming, negative = generating.
    Bidirectional(f64),
}

impl ElectricPower {
    pub fn consumption(w: f64) -> Result<Self, HaresError> {
        if !w.is_finite() || w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "ElectricPower::Consumption requires finite non-negative value, got {w}"
            )));
        }
        Ok(Self::Consumption(w))
    }

    pub fn generation(w: f64) -> Result<Self, HaresError> {
        if !w.is_finite() || w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "ElectricPower::Generation requires finite non-negative value, got {w}"
            )));
        }
        Ok(Self::Generation(w))
    }

    pub fn bidirectional(w: f64) -> Result<Self, HaresError> {
        if !w.is_finite() {
            return Err(HaresError::Equipment(format!(
                "ElectricPower::Bidirectional requires finite value, got {w}"
            )));
        }
        Ok(Self::Bidirectional(w))
    }

    /// Net consumption in W (watts): generation is negative, bidirectional
    /// follows sign.
    pub fn net_consumption_w(&self) -> f64 {
        match self {
            Self::Consumption(v) => *v,
            Self::Generation(v) => -*v,
            Self::Bidirectional(v) => *v,
        }
    }

    /// Equivalent to [`net_consumption_w()`](Self::net_consumption_w): positive = consuming, negative = generating.
    pub fn signed_w(&self) -> f64 {
        self.net_consumption_w()
    }

    /// True when the net power magnitude is zero - no load and no generation.
    pub fn is_zero(&self) -> bool {
        matches!(
            self,
            Self::Consumption(0.0) | Self::Generation(0.0) | Self::Bidirectional(0.0)
        )
    }
}

/// State of charge, constrained to [0.0, 1.0].
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Soc(f64);

impl Default for Soc {
    fn default() -> Self {
        Self(0.0)
    }
}

impl Soc {
    pub fn get(&self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Soc {
    type Error = HaresError;

    fn try_from(v: f64) -> Result<Self, Self::Error> {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(HaresError::Equipment(format!(
                "Soc must be in [0.0, 1.0], got {v}"
            )));
        }
        Ok(Self(v))
    }
}

/// Fuel consumption for thermal/combustion equipment.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FuelPower {
    pub fuel_type: FuelType,
    /// Fuel consumption rate in watts.
    pub consumption_w: f64,
}

impl FuelPower {
    pub fn new(fuel_type: FuelType, consumption_w: f64) -> Result<Self, HaresError> {
        if !consumption_w.is_finite() || consumption_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "FuelPower consumption_w must be finite and non-negative, got {consumption_w}"
            )));
        }
        Ok(Self {
            fuel_type,
            consumption_w,
        })
    }
}

/// Energy flow outputs from one equipment step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CoreFlows {
    pub electric_w: Option<ElectricPower>,
    /// Reactive power in kvar. Positive = inductive/lagging (IEEE 1547).
    pub reactive_power_var: Option<f64>,
    pub fuel_w: Option<FuelPower>,
    /// Net delivered thermal output in watts (positive = heating, negative = cooling),
    /// post-DSE. None for non-thermal equipment.
    pub thermal_output_w: Option<f64>,
    /// Delivered sensible cooling in watts (negative or zero). Post-DSE.
    /// None for non-cooling equipment.
    pub sensible_cooling_w: Option<f64>,
    /// Delivered latent cooling in watts (negative or zero). Post-DSE.
    /// None for non-cooling equipment.
    pub latent_cooling_w: Option<f64>,
}

impl CoreFlows {
    /// The flows of a step that delivered nothing: each flow these report,
    /// at zero, in the same sign convention.
    #[must_use]
    pub fn none_delivered(&self) -> Self {
        let zero = |v: Option<f64>| v.map(|_| 0.0);
        Self {
            electric_w: self.electric_w.map(|e| match e {
                ElectricPower::Consumption(_) => ElectricPower::Consumption(0.0),
                ElectricPower::Generation(_) => ElectricPower::Generation(0.0),
                ElectricPower::Bidirectional(_) => ElectricPower::Bidirectional(0.0),
            }),
            reactive_power_var: zero(self.reactive_power_var),
            fuel_w: self.fuel_w.map(|f| FuelPower {
                fuel_type: f.fuel_type,
                consumption_w: 0.0,
            }),
            thermal_output_w: zero(self.thermal_output_w),
            sensible_cooling_w: zero(self.sensible_cooling_w),
            latent_cooling_w: zero(self.latent_cooling_w),
        }
    }
}

/// Discrete/continuous state outputs from one equipment step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CoreState {
    pub operating_mode: Option<OperatingMode>,
    pub soc: Option<Soc>,
    /// Active compressor/heat-pump speed level (0-based). None when equipment
    /// has no discrete speeds or is off.
    pub speed_index: Option<u8>,
    /// Active thermal setpoint in °C: heating setpoint when heating, cooling
    /// setpoint when cooling, None when off or in deadband.
    pub setpoint_c: Option<f64>,
}

/// Equipment performance metrics from one step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CorePerformance {
    /// Coefficient of performance. For cooling equipment this is gross cooling
    /// (pre-DSE) over compressor-only electric input, per AHRI/SEER convention.
    /// None for non-compressor equipment.
    pub cop: Option<f64>,
    /// Main (compressor or primary heat-source) power in kW, excluding fan.
    /// OCHRE HVAC.py:575: main_power = total_input_kw - fan_kw.
    pub main_power_w: Option<f64>,
}

/// Typed output from one equipment simulation step.
///
/// Not persisted in checkpoints -- reconstructed each step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CoreOutput {
    pub flows: CoreFlows,
    pub state: CoreState,
    pub performance: CorePerformance,
}

/// Validates that CoreOutput and declared capabilities agree in both directions.
///
/// Declared capabilities must be populated, undeclared capabilities must remain
/// absent, and reactive power is only valid when real electric power is also
/// present. `warnings` is the caller's own record: every plausibility-bound
/// crossing (warn, not reject) is appended to it, and the caller that owns
/// the run's warning log lands it in `RunResult.warnings`, in every build.
pub fn validate_core_contract(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    let caps = desc.core_capabilities;

    if caps.contains(CoreCapabilities::REACTIVE) && !caps.contains(CoreCapabilities::ELECTRIC) {
        return Err(core_contract_static_detail_error(
            desc,
            caps,
            "REACTIVE requires ELECTRIC",
        ));
    }
    if co.flows.reactive_power_var.is_some() && co.flows.electric_w.is_none() {
        return Err(core_contract_static_detail_error(
            desc,
            caps,
            "flows.reactive_power_var requires flows.electric_w",
        ));
    }

    // Pack the populated fields into the same bit layout as CoreCapabilities
    // so required/undeclared presence is one mask comparison rather than one
    // branch per field. HAS_COP is excluded from the required mask: the COP of
    // a step with no compressor input (runtime 0, the mode Off or Standby) is
    // undefined, and the step publishes None, the output cell null (B-6). A
    // declared HAS_COP equipment that never reports a COP shows up as a run of
    // null COP cells, not a contract failure; the value's plausibility bounds
    // below still apply when it is present.
    let present_bits =
        capability_presence_bit(co.flows.electric_w.is_some(), CoreCapabilities::ELECTRIC)
            | capability_presence_bit(
                co.flows.reactive_power_var.is_some(),
                CoreCapabilities::REACTIVE,
            )
            | capability_presence_bit(co.flows.fuel_w.is_some(), CoreCapabilities::FUEL)
            | capability_presence_bit(co.state.soc.is_some(), CoreCapabilities::HAS_SOC)
            | capability_presence_bit(
                co.state.operating_mode.is_some(),
                CoreCapabilities::HAS_MODE,
            )
            | capability_presence_bit(
                co.flows.thermal_output_w.is_some(),
                CoreCapabilities::THERMAL,
            )
            | capability_presence_bit(co.state.speed_index.is_some(), CoreCapabilities::HAS_SPEED)
            | capability_presence_bit(
                co.state.setpoint_c.is_some(),
                CoreCapabilities::HAS_SETPOINT,
            )
            | capability_presence_bit(co.performance.cop.is_some(), CoreCapabilities::HAS_COP);
    let missing_bits = (caps.bits() & REQUIRED_CORE_CAPABILITY_BITS) & !present_bits;
    let unexpected_bits = present_bits & !caps.bits();
    if missing_bits != 0 || unexpected_bits != 0 {
        return Err(core_contract_mask_error(
            desc,
            caps,
            missing_bits,
            unexpected_bits,
        ));
    }

    // Read each optional numeric field once, then reject non-finite values in
    // the established order before any physical-range comparison so NaN/±∞
    // always reports the non-finite error rather than falling through a range
    // check.
    let thermal_output_w = co.flows.thermal_output_w;
    let sensible_cooling_w = co.flows.sensible_cooling_w;
    let latent_cooling_w = co.flows.latent_cooling_w;
    let setpoint_c = co.state.setpoint_c;
    let cop = co.performance.cop;
    let main_power_w = co.performance.main_power_w;
    reject_non_finite(
        desc,
        caps,
        "flows.reactive_power_var",
        co.flows.reactive_power_var,
    )?;
    reject_non_finite(desc, caps, "flows.thermal_output_w", thermal_output_w)?;
    reject_non_finite(desc, caps, "flows.sensible_cooling_w", sensible_cooling_w)?;
    reject_non_finite(desc, caps, "flows.latent_cooling_w", latent_cooling_w)?;
    reject_non_finite(desc, caps, "state.setpoint_c", setpoint_c)?;
    reject_non_finite(desc, caps, "performance.cop", cop)?;
    reject_non_finite(desc, caps, "performance.main_power_w", main_power_w)?;

    // --- physical-range validation ---
    // Error for physically impossible values; warn for implausible-but-possible.
    if let Some(c) = cop {
        if c < 0.0 {
            return Err(core_range_violation_error(
                desc,
                caps,
                CoreRangeViolation::NegativeCop(c),
            ));
        }
        if c > 20.0 {
            warn_implausible_cop(desc, c, warnings);
        }
    }

    if let Some(p) = main_power_w
        && p < 0.0
    {
        return Err(core_range_violation_error(
            desc,
            caps,
            CoreRangeViolation::NegativeMainPower(p),
        ));
    }

    if let Some(sc) = sensible_cooling_w
        && sc > 0.0
    {
        return Err(core_range_violation_error(
            desc,
            caps,
            CoreRangeViolation::PositiveSensibleCooling(sc),
        ));
    }

    if let Some(lc) = latent_cooling_w
        && lc > 0.0
    {
        return Err(core_range_violation_error(
            desc,
            caps,
            CoreRangeViolation::PositiveLatentCooling(lc),
        ));
    }

    // setpoint_c: [-50, 80] °C is the plausible residential HVAC range.
    // Values outside this are physically possible (extreme arctic climates,
    // industrial process heat) but rare - warn rather than reject.
    if let Some(sp) = setpoint_c
        && !(-50.0..=80.0).contains(&sp)
    {
        warn_setpoint_out_of_plausible_range(desc, sp, warnings);
    }

    // thermal_output_w: [-100 kW, 100 kW] soft plausibility range, warn-only;
    // far enough above residential equipment to signal W-vs-kW or curve bugs.
    if let Some(t) = thermal_output_w
        && !(-100_000.0..=100_000.0).contains(&t)
    {
        warn_thermal_output_out_of_plausible_range(desc, t, warnings);
    }

    // --- mode-vs-flows consistency checks ---
    crate::mode_flow_guard::check_mode_flow_consistency(desc, co)
        .map_err(|v| HaresError::Equipment(v.message))?;

    Ok(())
}

/// Packed presence bit for one declared `CoreCapabilities` field.
#[inline]
fn capability_presence_bit(present: bool, capability: CoreCapabilities) -> u16 {
    if present { capability.bits() } else { 0 }
}

/// Rejects a non-finite optional numeric field before any range comparison.
#[inline]
fn reject_non_finite(
    desc: &EquipmentDescriptor,
    caps: CoreCapabilities,
    field: &'static str,
    value: Option<f64>,
) -> Result<(), HaresError> {
    match value {
        Some(v) if !v.is_finite() => Err(core_non_finite_error(desc, caps, field, v)),
        _ => Ok(()),
    }
}

#[cold]
#[inline(never)]
fn core_contract_static_detail_error(
    desc: &EquipmentDescriptor,
    caps: CoreCapabilities,
    detail: &str,
) -> HaresError {
    HaresError::Equipment(format!(
        "core_output contract violation for '{}' ({:?}): {detail}",
        desc.name, caps
    ))
}

#[cold]
#[inline(never)]
fn core_non_finite_error(
    desc: &EquipmentDescriptor,
    caps: CoreCapabilities,
    field: &str,
    value: f64,
) -> HaresError {
    HaresError::Equipment(format!(
        "core_output contract violation for '{}' ({:?}): non-finite value in {field}={value}",
        desc.name, caps
    ))
}

/// Which capability-presence bit a missing/unexpected mask failure names,
/// in the order the diagnostic lists them.
const CORE_CONTRACT_FIELD_NAMES: [(CoreCapabilities, &str); 9] = [
    (CoreCapabilities::ELECTRIC, "flows.electric_w"),
    (CoreCapabilities::REACTIVE, "flows.reactive_power_var"),
    (CoreCapabilities::FUEL, "flows.fuel_w"),
    (CoreCapabilities::HAS_SOC, "state.soc"),
    (CoreCapabilities::HAS_MODE, "state.operating_mode"),
    (CoreCapabilities::THERMAL, "flows.thermal_output_w"),
    (CoreCapabilities::HAS_SPEED, "state.speed_index"),
    (CoreCapabilities::HAS_SETPOINT, "state.setpoint_c"),
    (CoreCapabilities::HAS_COP, "performance.cop"),
];

#[cold]
#[inline(never)]
fn core_contract_mask_error(
    desc: &EquipmentDescriptor,
    caps: CoreCapabilities,
    missing_bits: u16,
    unexpected_bits: u16,
) -> HaresError {
    let names = |bits: u16| -> String {
        CORE_CONTRACT_FIELD_NAMES
            .iter()
            .filter(|(capability, _)| bits & capability.bits() != 0)
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let missing = names(missing_bits);
    let unexpected = names(unexpected_bits);
    let mut details = Vec::new();
    if !missing.is_empty() {
        details.push(format!("missing {missing}"));
    }
    if !unexpected.is_empty() {
        details.push(format!("undeclared fields populated: {unexpected}"));
    }
    HaresError::Equipment(format!(
        "core_output contract violation for '{}' ({:?}): {}",
        desc.name,
        caps,
        details.join("; "),
    ))
}

/// A physically impossible core-output value rejected by `validate_core_contract`.
enum CoreRangeViolation {
    NegativeCop(f64),
    NegativeMainPower(f64),
    PositiveSensibleCooling(f64),
    PositiveLatentCooling(f64),
}

#[cold]
#[inline(never)]
fn core_range_violation_error(
    desc: &EquipmentDescriptor,
    caps: CoreCapabilities,
    violation: CoreRangeViolation,
) -> HaresError {
    let detail = match violation {
        CoreRangeViolation::NegativeCop(c) => format!(
            "performance.cop={c} must be >= 0.0; \
             negative COP is physically impossible \
             (COP = Q_thermal / W_electric, both ≥ 0 per AHRI 210/240-2023 §6.2)"
        ),
        CoreRangeViolation::NegativeMainPower(p) => format!(
            "performance.main_power_w={p} must be >= 0.0; \
             negative main power is physically impossible"
        ),
        CoreRangeViolation::PositiveSensibleCooling(sc) => format!(
            "flows.sensible_cooling_w={sc} must be <= 0.0; \
             positive sensible cooling violates the sign convention \
             (negative = heat removed from zone)"
        ),
        CoreRangeViolation::PositiveLatentCooling(lc) => format!(
            "flows.latent_cooling_w={lc} must be <= 0.0; \
             positive latent cooling violates the sign convention \
             (negative = moisture condensed from zone)"
        ),
    };
    HaresError::Equipment(format!(
        "core_output contract violation for '{}' ({:?}): {detail}",
        desc.name, caps
    ))
}

/// Warns once when a reported COP crosses the plausibility bound.
#[cold]
#[inline(never)]
fn warn_implausible_cop(desc: &EquipmentDescriptor, cop: f64, warnings: &mut Vec<Warning>) {
    warnings.push(Warning::new(
        desc.name.clone(),
        format!(
            "performance.cop={cop} exceeds the plausible bound of 20.0 \
             for residential vapor-compression equipment; may indicate \
             an inverted EIR curve or a percent-as-ratio bug"
        ),
    ));
    tracing::warn!(
        equipment = %desc.name,
        equipment_id = desc.id.0,
        cop = cop,
        "performance.cop={cop} exceeds the plausible bound of 20.0 for \
         residential vapor-compression equipment; may indicate an \
         inverted EIR curve or a percent-as-ratio bug"
    );
}

/// Warns once when a reported setpoint leaves the plausible residential range.
#[cold]
#[inline(never)]
fn warn_setpoint_out_of_plausible_range(
    desc: &EquipmentDescriptor,
    setpoint_c: f64,
    warnings: &mut Vec<Warning>,
) {
    warnings.push(Warning::new(
        desc.name.clone(),
        format!(
            "state.setpoint_c={setpoint_c} °C outside plausible residential HVAC range \
             [-50, 80]"
        ),
    ));
    if setpoint_c > 100.0 {
        tracing::warn!(
            equipment = %desc.name,
            equipment_id = desc.id.0,
            setpoint_c = setpoint_c,
            "setpoint_c={setpoint_c} °C outside plausible residential HVAC range [-50, 80] \
             and may indicate a Fahrenheit-to-Celsius conversion bug"
        );
    } else {
        tracing::warn!(
            equipment = %desc.name,
            equipment_id = desc.id.0,
            setpoint_c = setpoint_c,
            "setpoint_c={setpoint_c} °C outside plausible residential HVAC range [-50, 80]"
        );
    }
}

/// Warns once when a reported thermal output leaves the plausible range.
#[cold]
#[inline(never)]
fn warn_thermal_output_out_of_plausible_range(
    desc: &EquipmentDescriptor,
    thermal_output_w: f64,
    warnings: &mut Vec<Warning>,
) {
    warnings.push(Warning::new(
        desc.name.clone(),
        format!(
            "flows.thermal_output_w={thermal_output_w} W outside residential plausibility \
             range [-100, 100] kW; may indicate a W-vs-kW unit bug or a \
             performance-curve blow-up"
        ),
    ));
    tracing::warn!(
        equipment = %desc.name,
        equipment_id = desc.id.0,
        thermal_output_w = thermal_output_w,
        "thermal_output_w={thermal_output_w} W outside residential plausibility range \
         [-100, 100] kW; may indicate a W-vs-kW unit bug or a \
         performance-curve blow-up"
    );
}

/// Tolerance for [`validate_port_core_electrical_consistency`]: ~1e-6
/// relative for large magnitudes, 1e-6 absolute near zero. Wide enough to
/// absorb kW<->W round-trip float error, tight enough to catch sign flips,
/// unit mistakes, and dropped contributions.
const PORT_CORE_ELECTRICAL_TOL: f64 = 1e-6;

/// True when `expected` and `actual` differ by more than the combined
/// absolute/relative tolerance [`PORT_CORE_ELECTRICAL_TOL`]. A non-finite
/// difference (NaN/Inf leaking through the port or CoreOutput) is always a
/// mismatch.
#[inline]
fn port_core_mismatch(expected: f64, actual: f64) -> bool {
    // The healthy path is an exact match; NaN and infinities fall through
    // because `is_finite` rejects them, so non-finite values still mismatch.
    if expected == actual && expected.is_finite() {
        return false;
    }
    let diff = (expected - actual).abs();
    !diff.is_finite() || diff > PORT_CORE_ELECTRICAL_TOL * expected.abs().max(actual.abs()).max(1.0)
}

/// Validates that the electrical port contributions an equipment deposited
/// during one `step()` agree with the [`CoreOutput`] it reported for that
/// same step.
///
/// `pre` is a snapshot of the shared bus accumulator taken immediately
/// before the equipment stepped ([`ElectricalAccumulator`] is `Copy`);
/// `post` is the accumulator after the step, so the deltas are exactly this
/// equipment's contribution.
///
/// Checks (tolerance ~1e-6, relative for large magnitudes):
/// - `flows.electric_w == Some(Consumption(kw))` requires a port load delta
///   of `kw * 1000` W and a zero generation delta;
/// - `Some(Generation(kw))` requires a port generation delta of `-kw * 1000`
///   W and a zero load delta (catches sign-flipped generation);
/// - `Some(Bidirectional(kw))` requires a net active delta of `kw * 1000` W
///   (positive = consuming, negative = generating, per [`ElectricPower`]);
/// - `None` requires zero active-power contribution;
/// - the reactive port delta must equal
///   `flows.reactive_power_var.unwrap_or(0.0)` (signed, positive =
///   inductive/absorbing): equipment reporting `None` must contribute
///   exactly zero reactive power at the port.
pub fn validate_port_core_electrical_consistency(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    pre: ElectricalAccumulator,
    post: &ElectricalAccumulator,
) -> Result<(), HaresError> {
    let deltas = ElectricalDeltas {
        load_w: post.load_power_w - pre.load_power_w,
        generation_w: post.generation_power_w - pre.generation_power_w,
        reactive_var: post.reactive_power_var - pre.reactive_power_var,
    };

    match co.flows.electric_w {
        None => {
            if port_core_mismatch(0.0, deltas.load_w)
                || port_core_mismatch(0.0, deltas.generation_w)
            {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::ElectricNoneActiveContribution,
                    deltas,
                ));
            }
        }
        Some(ElectricPower::Consumption(w)) => {
            if port_core_mismatch(w, deltas.load_w) {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::ConsumptionLoad { reported_w: w },
                    deltas,
                ));
            }
            if port_core_mismatch(0.0, deltas.generation_w) {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::ConsumptionGeneration { reported_w: w },
                    deltas,
                ));
            }
        }
        Some(ElectricPower::Generation(w)) => {
            if port_core_mismatch(-w, deltas.generation_w) {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::GenerationGeneration { reported_w: w },
                    deltas,
                ));
            }
            if port_core_mismatch(0.0, deltas.load_w) {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::GenerationLoad { reported_w: w },
                    deltas,
                ));
            }
        }
        Some(ElectricPower::Bidirectional(w)) => {
            let net_delta_w = deltas.load_w + deltas.generation_w;
            if port_core_mismatch(w, net_delta_w) {
                return Err(electrical_consistency_error(
                    desc,
                    ElectricalMismatch::BidirectionalNet {
                        reported_w: w,
                        net_delta_w,
                    },
                    deltas,
                ));
            }
        }
    }

    let expected_q_var = co.flows.reactive_power_var.unwrap_or(0.0);
    if port_core_mismatch(expected_q_var, deltas.reactive_var) {
        return Err(electrical_consistency_error(
            desc,
            ElectricalMismatch::Reactive {
                reported_var: co.flows.reactive_power_var,
            },
            deltas,
        ));
    }

    Ok(())
}

/// The port deltas this step, carried into the cold diagnostic helper.
#[derive(Clone, Copy)]
struct ElectricalDeltas {
    load_w: f64,
    generation_w: f64,
    reactive_var: f64,
}

/// A port/core electrical mismatch identified on the hot path.
enum ElectricalMismatch {
    ElectricNoneActiveContribution,
    ConsumptionLoad { reported_w: f64 },
    ConsumptionGeneration { reported_w: f64 },
    GenerationGeneration { reported_w: f64 },
    GenerationLoad { reported_w: f64 },
    BidirectionalNet { reported_w: f64, net_delta_w: f64 },
    Reactive { reported_var: Option<f64> },
}

#[cold]
#[inline(never)]
fn electrical_consistency_error(
    desc: &EquipmentDescriptor,
    mismatch: ElectricalMismatch,
    deltas: ElectricalDeltas,
) -> HaresError {
    let detail = match mismatch {
        ElectricalMismatch::ElectricNoneActiveContribution => {
            "flows.electric_w is None but the electrical port received an \
             active-power contribution"
                .to_string()
        }
        ElectricalMismatch::ConsumptionLoad { reported_w } => format!(
            "flows.electric_w is Consumption({reported_w} W) but the port load delta \
             is {} W (expected {reported_w} W)",
            deltas.load_w
        ),
        ElectricalMismatch::ConsumptionGeneration { reported_w } => format!(
            "flows.electric_w is Consumption({reported_w} W) but the port received a \
             generation contribution of {} W (expected 0 W)",
            deltas.generation_w
        ),
        ElectricalMismatch::GenerationGeneration { reported_w } => {
            let expected_w = -reported_w;
            format!(
                "flows.electric_w is Generation({reported_w} W) but the port generation \
                 delta is {} W (expected {expected_w} W)",
                deltas.generation_w
            )
        }
        ElectricalMismatch::GenerationLoad { reported_w } => format!(
            "flows.electric_w is Generation({reported_w} W) but the port received a \
             load contribution of {} W (expected 0 W)",
            deltas.load_w
        ),
        ElectricalMismatch::BidirectionalNet {
            reported_w,
            net_delta_w,
        } => format!(
            "flows.electric_w is Bidirectional({reported_w} W) but the net port \
             active delta is {net_delta_w} W (expected {reported_w} W)"
        ),
        ElectricalMismatch::Reactive { reported_var } => {
            let expected_q_var = reported_var.unwrap_or(0.0);
            format!(
                "flows.reactive_power_var is {reported_var:?} but the port reactive delta is \
                 {} VAR (expected {expected_q_var} VAR)",
                deltas.reactive_var
            )
        }
    };
    HaresError::Equipment(format!(
        "port/core electrical consistency violation for '{}': {detail} \
         (port deltas this step: load {} W, generation \
         {} W, reactive {} VAR)",
        desc.name, deltas.load_w, deltas.generation_w, deltas.reactive_var,
    ))
}

/// Verifies that an HVAC equipment's reported thermal output equals the
/// sensible, radiant and latent HVAC contributions it deposited across all
/// zones. Other thermal categories have separate accounting contracts and do
/// not participate. `step_index` is optional context for the caller's error.
///
/// For a caller that tracks which thermal slot indices the equipment can
/// touch, [`validate_port_core_thermal_consistency_for_indices`] validates
/// the same aggregate over those indices without changing the calculation.
pub fn validate_port_core_thermal_consistency(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    pre: &PortSlots,
    post: &PortSlots,
    step_index: Option<u64>,
) -> Result<(), HaresError> {
    validate_hvac_thermal_consistency(desc, co, pre, post, ThermalSlotScope::All, step_index)
}

/// Index-scoped companion to [`validate_port_core_thermal_consistency`].
///
/// `indices` must be unique and in live [`PortSlots::thermal`] order (strictly
/// ascending); the selected slots are summed in that order, so validating the
/// full ordered table gives the same floating-point association, tolerance
/// boundary, and diagnostic as the full-table entry point. Non-HVAC equipment
/// returns `Ok(())` before the indices are inspected, matching the full-table
/// check.
pub fn validate_port_core_thermal_consistency_for_indices(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    pre: &PortSlots,
    post: &PortSlots,
    indices: &[usize],
    step_index: Option<u64>,
) -> Result<(), HaresError> {
    if desc.end_use == EndUse::HVAC_HEATING || desc.end_use == EndUse::HVAC_COOLING {
        debug_assert!(
            indices.windows(2).all(|pair| pair[0] < pair[1]),
            "HVAC thermal scope indices must be unique and in live thermal-table order"
        );
        debug_assert!(
            indices.iter().all(|&index| index < post.thermal.len()),
            "HVAC thermal scope index is out of bounds"
        );
    }
    validate_hvac_thermal_consistency(
        desc,
        co,
        pre,
        post,
        ThermalSlotScope::Indices(indices),
        step_index,
    )
}

/// Which thermal slots the shared HVAC aggregate check sums.
enum ThermalSlotScope<'a> {
    All,
    Indices(&'a [usize]),
}

/// One thermal slot's HVAC heating and cooling delta between `after` and
/// `before`: the sensible, radiant, and latent contributions of
/// [`ThermalCategory::HvacHeating`] and [`ThermalCategory::HvacCooling`].
/// Other thermal categories have separate accounting contracts and do not
/// participate.
#[must_use]
#[inline]
pub fn hvac_thermal_slot_delta(after: &ThermalAccumulator, before: &ThermalAccumulator) -> f64 {
    [ThermalCategory::HvacHeating, ThermalCategory::HvacCooling]
        .into_iter()
        .map(|cat| {
            let after_total = after.sensible_for_category(cat)
                + after.radiant_for_category(cat)
                + after.latent_for_category(cat);
            let before_total = before.sensible_for_category(cat)
                + before.radiant_for_category(cat)
                + before.latent_for_category(cat);
            after_total - before_total
        })
        .sum()
}

fn validate_hvac_thermal_consistency(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    pre: &PortSlots,
    post: &PortSlots,
    scope: ThermalSlotScope<'_>,
    step_index: Option<u64>,
) -> Result<(), HaresError> {
    if desc.end_use != EndUse::HVAC_HEATING && desc.end_use != EndUse::HVAC_COOLING {
        return Ok(());
    }
    debug_assert_eq!(post.thermal.len(), pre.thermal.len());
    let port_total: f64 = match scope {
        ThermalSlotScope::All => post
            .thermal
            .iter()
            .zip(&pre.thermal)
            .map(|(after, before)| hvac_thermal_slot_delta(after, before))
            .sum(),
        ThermalSlotScope::Indices(indices) => indices
            .iter()
            .map(|&index| hvac_thermal_slot_delta(&post.thermal[index], &pre.thermal[index]))
            .sum(),
    };
    let equip_total = co.flows.thermal_output_w.unwrap_or(0.0);
    let tolerance = 1.0_f64.max(1e-6 * port_total.abs());
    let diff = (port_total - equip_total).abs();
    if diff > tolerance {
        return Err(hvac_thermal_consistency_error(
            desc,
            port_total,
            equip_total,
            diff,
            step_index,
        ));
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn hvac_thermal_consistency_error(
    desc: &EquipmentDescriptor,
    port_total: f64,
    equip_total: f64,
    diff: f64,
    step_index: Option<u64>,
) -> HaresError {
    let step = step_index.map_or_else(String::new, |index| format!(" at step {index}"));
    HaresError::InvalidState(format!(
        "HVAC thermal consistency{step} for '{}': HVAC port total {port_total:.6} W \
         does not match equipment thermal_output_w {equip_total:.6} W \
         (diff {diff:.6} W)",
        desc.name,
    ))
}

bitflags! {
    /// Capabilities declared by equipment for CoreOutput validation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct CoreCapabilities: u16 {
        const ELECTRIC     = 0b0000_0000_0000_0001;
        const REACTIVE     = 0b0000_0000_0000_0010;
        const FUEL         = 0b0000_0000_0000_0100;
        const HAS_SOC      = 0b0000_0000_0000_1000;
        const HAS_MODE     = 0b0000_0000_0001_0000;
        const THERMAL      = 0b0000_0000_0010_0000;
        const HAS_SPEED    = 0b0000_0000_0100_0000;
        const HAS_SETPOINT = 0b0000_0000_1000_0000;
        const HAS_COP      = 0b0000_0001_0000_0000;
    }
}

/// `CoreCapabilities` bits whose declared capability requires a populated
/// `CoreOutput` field. `HAS_COP` is excluded: COP may be absent on an off or
/// standby step while still being valid when declared.
const REQUIRED_CORE_CAPABILITY_BITS: u16 =
    CoreCapabilities::all().bits() & !CoreCapabilities::HAS_COP.bits();

/// Describes one telemetry channel exposed by an equipment model.
///
/// Declared in `crate::output` with the typed output-variable model the
/// catalogue is built from; re-exported here because the descriptor is the
/// equipment-facing declaration surface.
pub use crate::output::TelemetryField;

macro_rules! impl_id_type {
    ($name:ident, $inner:ty) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl From<$inner> for $name {
            fn from(v: $inner) -> Self {
                Self(v)
            }
        }

        impl From<$name> for $inner {
            fn from(id: $name) -> Self {
                id.0
            }
        }
    };
}

impl_id_type!(EquipmentId, u32);
impl_id_type!(DomainId, u16);
impl_id_type!(LoopId, u16);
impl_id_type!(ProtocolId, u16);

/// Static metadata advertised by each equipment model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EquipmentDescriptor {
    pub id: EquipmentId,
    pub name: String,
    pub end_use: EndUse,
    /// Human-readable equipment type string.
    ///
    /// Use `Cow::Borrowed("Literal")` for compile-time constants (zero allocation).
    /// Use `Cow::Owned(string)` for runtime-constructed names (e.g., Python adapters
    /// or config-driven equipment).
    pub equipment_type: Cow<'static, str>,
    pub zone: Option<ZoneId>,
    pub fuel: FuelType,
    pub stage: ExecutionStage,
    pub control_capabilities: ControlCapabilities,
    pub core_capabilities: CoreCapabilities,
    pub telemetry_fields: Vec<TelemetryField>,
    /// HPXML-resolved zone type label (e.g. "conditioned", "garage").
    /// Set by water heater constructors when a `<Location>` was parsed;
    /// `None` for equipment types that do not have a zone location concept.
    pub zone_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ZoneId;

    /// The two-argument form the contract tests read through, over a
    /// throwaway warning record; the warnings' own record behavior is the
    /// `implausible_cop_warns_into_the_caller_supplied_record` test's,
    /// which calls the three-argument form directly.
    fn validate_core_contract(
        desc: &EquipmentDescriptor,
        co: &CoreOutput,
    ) -> Result<(), HaresError> {
        super::validate_core_contract(desc, co, &mut Vec::new())
    }

    /// A descriptor with the capabilities a cop-carrying CoreOutput needs:
    /// electric power, a mode and COP.
    fn cop_descriptor() -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(42),
            name: "Heat Pump #1".to_string(),
            end_use: EndUse::HVAC_HEATING,
            equipment_type: Cow::Borrowed("Heat Pump"),
            zone: Some(ZoneId(1)),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::THERMAL_SETPOINT,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::HAS_COP,
            telemetry_fields: vec![TelemetryField::power_kw(
                "electric_w",
                "Active electrical power",
            )],
            zone_type: None,
        }
    }

    fn cop_core_output(cop: f64) -> CoreOutput {
        CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::On),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(cop),
                main_power_w: Some(1.0),
            },
        }
    }

    /// A plausibility-bound crossing (COP past the bound) is a warning the
    /// caller's own record receives, not a process-global counter: the
    /// dwelling supplies the vec and lands it in `RunResult.warnings`, in
    /// every build.
    #[test]
    fn implausible_cop_warns_into_the_caller_supplied_record() {
        let desc = cop_descriptor();
        let co = cop_core_output(42.0);
        let mut warnings = Vec::new();
        super::validate_core_contract(&desc, &co, &mut warnings)
            .expect("a plausibility-bound crossing warns, it does not reject");
        assert_eq!(warnings.len(), 1, "one warning for one implausible cop");
        assert!(
            warnings[0].message.contains("performance.cop"),
            "the warning names the field, got: {}",
            warnings[0].message
        );
        assert_eq!(warnings[0].source.as_ref(), "Heat Pump #1");
    }

    /// COP == 0 is the documented-valid off-or-transition state (zero
    /// useful output, zero work input): it records no warning, or every
    /// idling step of every home would degrade the run.
    #[test]
    fn zero_cop_is_valid_and_records_nothing() {
        let desc = cop_descriptor();
        let co = cop_core_output(0.0);
        let mut warnings = Vec::new();
        super::validate_core_contract(&desc, &co, &mut warnings)
            .expect("cop == 0 is valid for off or transition equipment");
        assert!(warnings.is_empty(), "no warning for the valid zero cop");
    }

    #[test]
    fn equipment_descriptor_round_trips_through_json() {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(42),
            name: "Battery #1".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Battery"),
            zone: Some(ZoneId(1)),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Electrical,
            control_capabilities: ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::THERMAL_SETPOINT,
            core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_SOC,
            telemetry_fields: vec![TelemetryField::power_kw(
                "electric_w",
                "Active electrical power",
            )],
            zone_type: None,
        };

        let json = serde_json::to_string(&descriptor).expect("serialize descriptor");
        let decoded: EquipmentDescriptor =
            serde_json::from_str(&json).expect("deserialize descriptor");
        assert_eq!(decoded, descriptor);
    }

    #[test]
    fn value_types_round_trip_through_json() {
        let id_json = serde_json::to_string(&EquipmentId(7)).expect("serialize equipment id");
        let id: EquipmentId = serde_json::from_str(&id_json).expect("deserialize equipment id");
        assert_eq!(id, EquipmentId(7));

        let domain_json = serde_json::to_string(&DomainId(1)).expect("serialize domain id");
        let domain: DomainId = serde_json::from_str(&domain_json).expect("deserialize domain id");
        assert_eq!(domain, DomainId(1));

        let loop_json = serde_json::to_string(&LoopId(2)).expect("serialize loop id");
        let loop_id: LoopId = serde_json::from_str(&loop_json).expect("deserialize loop id");
        assert_eq!(loop_id, LoopId(2));

        let protocol_json = serde_json::to_string(&ProtocolId(3)).expect("serialize protocol id");
        let protocol: ProtocolId =
            serde_json::from_str(&protocol_json).expect("deserialize protocol id");
        assert_eq!(protocol, ProtocolId(3));

        let end_use_json = serde_json::to_string(&EndUse::VENTILATION).expect("serialize end use");
        let end_use: EndUse = serde_json::from_str(&end_use_json).expect("deserialize end use");
        assert_eq!(end_use, EndUse::VENTILATION);

        let fuel_json = serde_json::to_string(&FuelType::None).expect("serialize fuel type");
        let fuel: FuelType = serde_json::from_str(&fuel_json).expect("deserialize fuel type");
        assert_eq!(fuel, FuelType::None);

        let stage_json =
            serde_json::to_string(&ExecutionStage::Thermal).expect("serialize execution stage");
        let stage: ExecutionStage =
            serde_json::from_str(&stage_json).expect("deserialize execution stage");
        assert_eq!(stage, ExecutionStage::Thermal);

        let mode_json = serde_json::to_string(&OperatingMode::Defrost).expect("serialize mode");
        let mode: OperatingMode = serde_json::from_str(&mode_json).expect("deserialize mode");
        assert_eq!(mode, OperatingMode::Defrost);

        let fluid_json = serde_json::to_string(&FluidType::Glycol).expect("serialize fluid type");
        let fluid: FluidType = serde_json::from_str(&fluid_json).expect("deserialize fluid type");
        assert_eq!(fluid, FluidType::Glycol);

        let lut_json =
            serde_json::to_string(&BatteryLutType::ChargingCurve).expect("serialize lut type");
        let lut: BatteryLutType = serde_json::from_str(&lut_json).expect("deserialize lut type");
        assert_eq!(lut, BatteryLutType::ChargingCurve);
    }

    #[test]
    fn new_operating_mode_variants_round_trip_through_json() {
        let modes = vec![
            OperatingMode::Charging,
            OperatingMode::Discharging,
            OperatingMode::HeatingHP,
            OperatingMode::HeatingER,
            OperatingMode::HeatingHPAndER,
            OperatingMode::HeatPumpWH,
            OperatingMode::BackupElement,
            OperatingMode::On,
        ];
        for mode in modes {
            let json = serde_json::to_string(&mode).expect("serialize mode");
            let decoded: OperatingMode = serde_json::from_str(&json).expect("deserialize mode");
            assert_eq!(decoded, mode);
        }
    }

    #[test]
    fn equipment_descriptor_with_no_zone_round_trips() {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(1),
            name: "Test".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Generic"),
            zone: None,
            fuel: FuelType::None,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::empty(),
            telemetry_fields: vec![],
            zone_type: None,
        };
        let json = serde_json::to_string(&descriptor).expect("serialize");
        let decoded: EquipmentDescriptor = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, descriptor);
    }

    #[test]
    fn end_use_as_str_returns_stable_identifiers() {
        assert_eq!(EndUse::HVAC_HEATING.as_str(), "hvac_heating");
        assert_eq!(EndUse::HVAC_COOLING.as_str(), "hvac_cooling");
        assert_eq!(EndUse::WATER_HEATING.as_str(), "water_heating");
        assert_eq!(EndUse::LIGHTING.as_str(), "lighting");
        assert_eq!(EndUse::PLUG_LOADS.as_str(), "plug_loads");
        assert_eq!(EndUse::REFRIGERATION.as_str(), "refrigeration");
        assert_eq!(EndUse::VENTILATION.as_str(), "ventilation");
        assert_eq!(EndUse::BATTERY.as_str(), "battery");
        assert_eq!(EndUse::PV.as_str(), "pv");
        assert_eq!(EndUse::EV.as_str(), "ev");
        assert_eq!(EndUse::GENERATOR.as_str(), "generator");
        assert_eq!(EndUse::COOKING.as_str(), "cooking");
        assert_eq!(EndUse::LAUNDRY.as_str(), "laundry");
        assert_eq!(EndUse::DISHWASHER.as_str(), "dishwasher");
        assert_eq!(EndUse::POOL_PUMP.as_str(), "pool_pump");
        assert_eq!(EndUse::POOL_HEATER.as_str(), "pool_heater");
        assert_eq!(EndUse::SPA_PUMP.as_str(), "spa_pump");
        assert_eq!(EndUse::SPA_HEATER.as_str(), "spa_heater");
        assert_eq!(EndUse::CEILING_FAN.as_str(), "ceiling_fan");
        assert_eq!(EndUse::DEHUMIDIFIER.as_str(), "dehumidifier");
        assert_eq!(EndUse::OTHER.as_str(), "other");
    }

    /// The standard end-use table, spelled out independently of the
    /// macro that generates the production surfaces: the canonical
    /// order, keys, and display names every per-end-use observation
    /// channel and rollup depends on. Editing the macro table fails
    /// here unless the published contract really changed with it.
    #[test]
    fn standard_end_uses_canonical_order_keys_and_display_round_trip() {
        const EXPECTED: [(&str, &str); 21] = [
            ("hvac_heating", "HVAC Heating"),
            ("hvac_cooling", "HVAC Cooling"),
            ("water_heating", "Water Heating"),
            ("lighting", "Lighting"),
            ("plug_loads", "Plug Loads"),
            ("refrigeration", "Refrigeration"),
            ("ventilation", "Ventilation"),
            ("battery", "Battery"),
            ("pv", "PV"),
            ("ev", "EV"),
            ("generator", "Generator"),
            ("cooking", "Cooking"),
            ("laundry", "Laundry"),
            ("dishwasher", "Dishwasher"),
            ("pool_pump", "Pool Pump"),
            ("pool_heater", "Pool Heater"),
            ("spa_pump", "Spa Pump"),
            ("spa_heater", "Spa Heater"),
            ("ceiling_fan", "Ceiling Fan"),
            ("dehumidifier", "Dehumidifier"),
            ("other", "Other"),
        ];

        assert_eq!(EndUse::STANDARD_COUNT, EXPECTED.len());
        assert_eq!(EndUse::STANDARD_END_USES.len(), EXPECTED.len());
        assert_eq!(EndUse::BATTERY_STANDARD_INDEX, 7);
        assert_eq!(EndUse::PV_STANDARD_INDEX, 8);
        assert_eq!(
            EndUse::STANDARD_END_USES[EndUse::BATTERY_STANDARD_INDEX],
            EndUse::BATTERY
        );
        assert_eq!(
            EndUse::STANDARD_END_USES[EndUse::PV_STANDARD_INDEX],
            EndUse::PV
        );

        for (index, (key, display)) in EXPECTED.iter().enumerate() {
            let end_use = &EndUse::STANDARD_END_USES[index];
            assert_eq!(end_use.as_str(), *key, "canonical position {index}");
            assert_eq!(end_use.standard_index(), Some(index), "for {key}");
            assert_eq!(EndUse::standard_index_from_str(key), Some(index));
            assert!(end_use.is_standard());
            assert_eq!(end_use.display_name(), *display, "display name for {key}");
            let round = EndUse::from_display(display)
                .unwrap_or_else(|| panic!("'{display}' must reverse to its end use"));
            assert_eq!(round, *end_use, "'{display}' round-trips");
            assert!(round.is_standard());
        }
    }

    /// Lookups fail closed for anything that is not a standard end use,
    /// and a custom end use displays as its own key without a display
    /// round trip.
    #[test]
    fn end_use_unknown_and_custom_lookups_fail_closed() {
        assert_eq!(EndUse::standard_index_from_str("ice_storage"), None);
        assert_eq!(EndUse::standard_index_from_str(""), None);
        // A display name is not a key, and a key is not a display name.
        assert_eq!(EndUse::standard_index_from_str("HVAC Heating"), None);
        assert_eq!(EndUse::from_display("hvac_heating"), None);
        // A non-display name reverses to nothing: an equipment class
        // name is not an end-use display name.
        assert_eq!(EndUse::from_display("ASHP Heater"), None);
        assert_eq!(EndUse::from_display("Total"), None);
        assert_eq!(EndUse::from_display(""), None);

        let custom = EndUse::custom("ice_storage");
        assert_eq!(custom.standard_index(), None);
        assert!(!custom.is_standard());
        assert_eq!(custom.display_name(), "ice_storage");
        assert_eq!(EndUse::from_display("ice_storage"), None);
    }

    /// The HVAC-or-water-heating family predicate: the end uses whose
    /// equipment carries the HVAC column family. The pool and spa
    /// heaters' end uses are not in it (the retired name classifier's
    /// "heater" substring put them in), and the water heating end use is
    /// (the family's columns serve the tanks' setpoints too).
    #[test]
    fn hvac_or_water_heating_family_members() {
        assert!(EndUse::HVAC_HEATING.is_hvac_or_water_heating());
        assert!(EndUse::HVAC_COOLING.is_hvac_or_water_heating());
        assert!(EndUse::DEHUMIDIFIER.is_hvac_or_water_heating());
        assert!(EndUse::WATER_HEATING.is_hvac_or_water_heating());
        assert!(!EndUse::POOL_HEATER.is_hvac_or_water_heating());
        assert!(!EndUse::SPA_HEATER.is_hvac_or_water_heating());
        assert!(!EndUse::BATTERY.is_hvac_or_water_heating());
        assert!(!EndUse::OTHER.is_hvac_or_water_heating());
        assert!(!EndUse::custom("ice_storage").is_hvac_or_water_heating());
    }

    /// The cooling family predicate: the SHR and latent-gains columns
    /// follow the cooling and dehumidification end uses.
    #[test]
    fn cooling_family_members() {
        assert!(EndUse::HVAC_COOLING.is_cooling_family());
        assert!(EndUse::DEHUMIDIFIER.is_cooling_family());
        assert!(!EndUse::HVAC_HEATING.is_cooling_family());
        assert!(!EndUse::POOL_HEATER.is_cooling_family());
        assert!(!EndUse::WATER_HEATING.is_cooling_family());
    }

    #[test]
    fn custom_end_use_creation_and_comparison() {
        let custom = EndUse::custom("heat_pump_water_heater");
        assert_eq!(custom.as_str(), "heat_pump_water_heater");
        assert!(!custom.is_standard());

        // Two custom end uses with same string are equal
        let custom2 = EndUse::custom("heat_pump_water_heater");
        assert_eq!(custom, custom2);

        // Different custom end uses are not equal
        let different = EndUse::custom("ice_storage");
        assert_ne!(custom, different);
    }

    #[test]
    fn custom_end_use_round_trips_through_json() {
        let custom = EndUse::custom("vehicle_to_grid_charger");
        let json = serde_json::to_string(&custom).expect("serialize custom end use");
        let decoded: EndUse = serde_json::from_str(&json).expect("deserialize custom end use");
        assert_eq!(decoded, custom);
        assert_eq!(decoded.as_str(), "vehicle_to_grid_charger");
    }

    #[test]
    fn standard_end_use_is_standard_returns_true() {
        assert!(EndUse::HVAC_HEATING.is_standard());
        assert!(EndUse::BATTERY.is_standard());
        assert!(EndUse::OTHER.is_standard());
        assert!(EndUse::COOKING.is_standard());
        assert!(EndUse::LAUNDRY.is_standard());
        assert!(EndUse::DISHWASHER.is_standard());
        assert!(EndUse::POOL_PUMP.is_standard());
        assert!(EndUse::POOL_HEATER.is_standard());
        assert!(EndUse::SPA_PUMP.is_standard());
        assert!(EndUse::SPA_HEATER.is_standard());
        assert!(EndUse::CEILING_FAN.is_standard());
    }

    #[test]
    fn custom_end_use_is_standard_returns_false() {
        let custom = EndUse::custom("novel_equipment_type");
        assert!(!custom.is_standard());
    }

    #[test]
    fn custom_end_use_in_equipment_descriptor_round_trips() {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(42),
            name: "NovelDevice".to_string(),
            end_use: EndUse::custom("my_custom_category"),
            equipment_type: Cow::Borrowed("CustomType"),
            zone: Some(ZoneId(1)),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::POWER_SETPOINT,
            core_capabilities: CoreCapabilities::empty(),
            telemetry_fields: vec![],
            zone_type: None,
        };

        let json =
            serde_json::to_string(&descriptor).expect("serialize descriptor with custom end use");
        let decoded: EquipmentDescriptor = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(decoded.end_use, EndUse::custom("my_custom_category"));
        assert!(!decoded.end_use.is_standard());
    }

    #[test]
    fn end_use_from_string_and_static_str() {
        let from_static: EndUse = "hvac_heating".into();
        assert_eq!(from_static, EndUse::HVAC_HEATING);

        let from_string: EndUse = "custom_from_string".to_string().into();
        assert_eq!(from_string.as_str(), "custom_from_string");
    }

    #[test]
    fn ideal_capacity_mode_default_is_auto() {
        let mode: IdealCapacityMode = Default::default();
        assert_eq!(mode, IdealCapacityMode::Auto);
    }

    #[test]
    fn ideal_capacity_mode_round_trips_through_json() {
        let modes = vec![
            IdealCapacityMode::Auto,
            IdealCapacityMode::On,
            IdealCapacityMode::Off,
        ];
        for mode in modes {
            let json = serde_json::to_string(&mode).expect("serialize mode");
            let decoded: IdealCapacityMode = serde_json::from_str(&json).expect("deserialize mode");
            assert_eq!(decoded, mode);
        }
    }

    #[test]
    fn battery_chemistry_round_trips_through_json() {
        for chem in [
            BatteryChemistry::Nmc,
            BatteryChemistry::Lfp,
            BatteryChemistry::Nca,
            BatteryChemistry::Lto,
        ] {
            let json = serde_json::to_string(&chem).expect("serialize");
            let decoded: BatteryChemistry = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, chem);
        }
    }

    #[test]
    fn battery_chemistry_from_str_case_insensitive() {
        assert_eq!(
            "nmc".parse::<BatteryChemistry>().unwrap(),
            BatteryChemistry::Nmc
        );
        assert_eq!(
            "NMC".parse::<BatteryChemistry>().unwrap(),
            BatteryChemistry::Nmc
        );
        assert_eq!(
            "Lfp".parse::<BatteryChemistry>().unwrap(),
            BatteryChemistry::Lfp
        );
        assert!("invalid".parse::<BatteryChemistry>().is_err());
    }

    #[test]
    fn battery_chemistry_display() {
        assert_eq!(BatteryChemistry::Nmc.to_string(), "NMC");
        assert_eq!(BatteryChemistry::Lfp.to_string(), "LFP");
        assert_eq!(BatteryChemistry::Nca.to_string(), "NCA");
        assert_eq!(BatteryChemistry::Lto.to_string(), "LTO");
    }

    #[test]
    fn battery_chemistry_config_str() {
        assert_eq!(BatteryChemistry::Nmc.as_config_str(), "nmc");
        assert_eq!(BatteryChemistry::Lfp.as_config_str(), "lfp");
        assert_eq!(BatteryChemistry::Nca.as_config_str(), "nca");
        assert_eq!(BatteryChemistry::Lto.as_config_str(), "lto");
    }

    #[test]
    fn charging_level_round_trips_through_json() {
        for level in [ChargingLevel::L1, ChargingLevel::L2] {
            let json = serde_json::to_string(&level).expect("serialize");
            let decoded: ChargingLevel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, level);
        }
    }

    #[test]
    fn charging_level_from_str_and_display() {
        assert_eq!("l1".parse::<ChargingLevel>().unwrap(), ChargingLevel::L1);
        assert_eq!("L2".parse::<ChargingLevel>().unwrap(), ChargingLevel::L2);
        assert_eq!(ChargingLevel::L1.to_string(), "L1");
        assert_eq!(ChargingLevel::L2.to_string(), "L2");
    }

    #[test]
    fn vehicle_type_round_trips_through_json() {
        for vt in [VehicleType::Bev, VehicleType::Phev] {
            let json = serde_json::to_string(&vt).expect("serialize");
            let decoded: VehicleType = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, vt);
        }
    }

    #[test]
    fn vehicle_type_from_str_and_display() {
        assert_eq!("bev".parse::<VehicleType>().unwrap(), VehicleType::Bev);
        assert_eq!("PHEV".parse::<VehicleType>().unwrap(), VehicleType::Phev);
        assert_eq!(VehicleType::Bev.to_string(), "BEV");
        assert_eq!(VehicleType::Phev.to_string(), "PHEV");
    }

    #[test]
    fn ev_connection_state_default_is_home_plugged_in() {
        assert_eq!(
            EvConnectionState::default(),
            EvConnectionState::HomePluggedIn
        );
    }

    #[test]
    fn ev_connection_state_from_str_and_display() {
        for state in [
            EvConnectionState::HomePluggedIn,
            EvConnectionState::AwayPluggedIn,
            EvConnectionState::Disconnected,
        ] {
            let s = state.to_string();
            assert_eq!(s.parse::<EvConnectionState>().unwrap(), state);
        }
        assert!("invalid".parse::<EvConnectionState>().is_err());
    }

    #[test]
    fn ev_connection_state_round_trips_through_json() {
        for state in [
            EvConnectionState::HomePluggedIn,
            EvConnectionState::AwayPluggedIn,
            EvConnectionState::Disconnected,
        ] {
            let json = serde_json::to_string(&state).expect("serialize");
            let decoded: EvConnectionState = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, state);
        }
    }

    #[test]
    fn ev_driver_mode_default_is_auto() {
        assert_eq!(EvDriverMode::default(), EvDriverMode::Auto);
    }

    #[test]
    fn ev_driver_mode_from_str_and_display() {
        assert_eq!(EvDriverMode::Auto.to_string(), "Auto");
        assert_eq!(EvDriverMode::Manual.to_string(), "Manual");
        // Case-insensitive, matching the sibling EV enums.
        assert_eq!("auto".parse::<EvDriverMode>().unwrap(), EvDriverMode::Auto);
        assert_eq!("AUTO".parse::<EvDriverMode>().unwrap(), EvDriverMode::Auto);
        assert_eq!(
            "Manual".parse::<EvDriverMode>().unwrap(),
            EvDriverMode::Manual
        );
        assert_eq!(
            "mAnUaL".parse::<EvDriverMode>().unwrap(),
            EvDriverMode::Manual
        );
        // Strict: near-misses and unknown values are rejected.
        for bad in ["automatic", "autos", "manual mode", "", "on", "off"] {
            assert!(
                bad.parse::<EvDriverMode>().is_err(),
                "'{bad}' must not parse as an EvDriverMode"
            );
        }
    }

    #[test]
    fn ev_driver_mode_round_trips_through_json() {
        for mode in [EvDriverMode::Auto, EvDriverMode::Manual] {
            let json = serde_json::to_string(&mode).expect("serialize");
            let decoded: EvDriverMode = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, mode);
        }
        assert!(serde_json::from_str::<EvDriverMode>("\"Automatic\"").is_err());
    }

    #[test]
    fn plug_in_policy_round_trips_through_json() {
        let policies = vec![
            PlugInPolicy::Always,
            PlugInPolicy::LowSoc { threshold: 0.2 },
        ];
        for policy in policies {
            let json = serde_json::to_string(&policy).expect("serialize");
            let decoded: PlugInPolicy = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, policy);
        }
    }

    #[test]
    fn charging_strategy_round_trips_through_json() {
        let strategies = vec![
            ChargingStrategy::Immediate { target_soc: 0.9 },
            ChargingStrategy::Nightly {
                off_peak_start_hour: 22.0,
                off_peak_end_hour: 6.0,
                target_soc: 0.9,
            },
            ChargingStrategy::LowSoc {
                threshold: 0.2,
                target_soc: 0.8,
            },
            ChargingStrategy::QuickThenWait { partial_soc: 0.5 },
            ChargingStrategy::PreDeparture {
                target_soc: 0.95,
                departure_schedule: vec![],
            },
            ChargingStrategy::TouAware {
                target_soc: 0.85,
                departure_schedule: vec![],
                charge_buffer_hours: 2.0,
            },
            ChargingStrategy::V2H {
                discharge_threshold_soc: 0.8,
                min_soc: 0.2,
            },
            ChargingStrategy::V2G {
                min_soc: 0.2,
                max_export_w: 7.0,
                price_threshold: 0.15,
            },
            ChargingStrategy::SolarSurplus {
                min_charge_rate_w: 1.4,
                departure_schedule: vec![],
            },
        ];
        for strategy in strategies {
            let json = serde_json::to_string(&strategy).expect("serialize");
            let decoded: ChargingStrategy = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, strategy);
        }
    }

    #[test]
    fn charging_strategy_serde_produces_expected_json() {
        let nightly = ChargingStrategy::Nightly {
            off_peak_start_hour: 22.0,
            off_peak_end_hour: 6.0,
            target_soc: 0.9,
        };
        let json = serde_json::to_string(&nightly).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse");
        let inner = value.get("Nightly").expect("expected Nightly key");
        assert_eq!(inner["off_peak_start_hour"], 22.0);
        assert_eq!(inner["off_peak_end_hour"], 6.0);
        assert_eq!(inner["target_soc"], 0.9);

        let immediate = ChargingStrategy::Immediate { target_soc: 1.0 };
        let json = serde_json::to_string(&immediate).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(value["Immediate"]["target_soc"], 1.0);
    }

    #[test]
    fn charging_strategy_cross_deserialize_from_raw_json() {
        let raw = r#"{"LowSoc":{"threshold":0.15,"target_soc":0.7}}"#;
        let decoded: ChargingStrategy = serde_json::from_str(raw).expect("deserialize raw JSON");
        assert_eq!(
            decoded,
            ChargingStrategy::LowSoc {
                threshold: 0.15,
                target_soc: 0.7
            }
        );
    }

    #[test]
    fn bms_mode_default_is_manual() {
        assert_eq!(BmsMode::default(), BmsMode::Manual);
    }

    #[test]
    fn bms_mode_self_consumption_serde() {
        let mode = BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: true,
            surplus_deadband_w: 0.0,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_tou_optimization_serde() {
        let mode = BmsMode::TimeOfUseOptimization {
            reserve_soc: 0.2,
            charge_threshold_percentile: 0.25,
            discharge_threshold_percentile: 0.75,
            solar_only_charging: false,
            price_deadband: 0.0,
            min_duration_steps: None,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_backup_reserve_serde() {
        let mode = BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: 0.5,
            soc_deadband: 0.0,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_demand_response_nested_serde() {
        let mode = BmsMode::DemandResponse {
            base_mode: Box::new(BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.9,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            }),
            dr_discharge_rate: 0.8,
            min_soc_during_dr: 0.15,
            dr_deactivation_multiplier: 0.0,
            min_duration_steps: None,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_scheduled_serde() {
        let mode = BmsMode::Scheduled {
            windows: vec![BmsScheduleWindow {
                time_window: BmsTimeWindow {
                    day: crate::DayFilter::Weekdays,
                    start_minute: 0,
                    end_minute: 360,
                },
                action: BmsAction::Charge { rate_fraction: 1.0 },
            }],
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_storm_watch_nested_serde() {
        let mode = BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::WeatherSignal {
                wind_speed_threshold_m_s: 25.0,
                wind_speed_deactivation_threshold_m_s: 0.0,
            },
            base_mode: Box::new(BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.95,
                solar_only_charging: true,
                surplus_deadband_w: 0.0,
            }),
            min_duration_steps: None,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn bms_mode_deep_nesting() {
        let mode = BmsMode::StormWatch {
            target_soc: 1.0,
            trigger: StormWatchTrigger::ManualEnable,
            base_mode: Box::new(BmsMode::DemandResponse {
                base_mode: Box::new(BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 0.9,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                }),
                dr_discharge_rate: 0.7,
                min_soc_during_dr: 0.2,
                dr_deactivation_multiplier: 0.0,
                min_duration_steps: None,
            }),
            min_duration_steps: None,
        };
        let json = serde_json::to_string(&mode).unwrap();
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn grid_export_rule_default_is_unrestricted() {
        assert_eq!(GridExportRule::default(), GridExportRule::Unrestricted);
    }

    #[test]
    fn bms_mode_manual_serde() {
        let mode = BmsMode::Manual;
        let json = serde_json::to_string(&mode).unwrap();
        assert_eq!(json, r#""Manual""#);
        let back: BmsMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mode);
    }

    #[test]
    fn grid_export_rule_serde() {
        for rule in [
            GridExportRule::SolarOnly,
            GridExportRule::Unrestricted,
            GridExportRule::Disabled,
        ] {
            let json = serde_json::to_string(&rule).unwrap();
            let back: GridExportRule = serde_json::from_str(&json).unwrap();
            assert_eq!(back, rule);
        }
    }

    #[test]
    fn bms_mode_validate_rejects_invalid_fractions() {
        let bad_soc = BmsMode::SelfConsumption {
            min_soc: -0.1,
            max_soc: 0.9,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        assert!(bad_soc.validate().is_err());

        let nan_rate = BmsMode::BackupReserve {
            target_soc: 0.8,
            charge_from_grid: true,
            charge_rate_fraction: f64::NAN,
            soc_deadband: 0.0,
        };
        assert!(nan_rate.validate().is_err());

        let over_one = BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 1.5,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        assert!(over_one.validate().is_err());
    }

    #[test]
    fn bms_mode_validate_rejects_inverted_soc() {
        let inverted = BmsMode::SelfConsumption {
            min_soc: 0.9,
            max_soc: 0.1,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        assert!(inverted.validate().is_err());
    }

    #[test]
    fn bms_mode_validate_accepts_valid() {
        let mode = BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.9,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        assert!(mode.validate().is_ok());

        assert!(BmsMode::Manual.validate().is_ok());
    }

    #[test]
    fn bms_action_validate_rejects_invalid() {
        assert!(
            BmsAction::Charge {
                rate_fraction: -0.1
            }
            .validate()
            .is_err()
        );
        assert!(
            BmsAction::Discharge { rate_fraction: 1.1 }
                .validate()
                .is_err()
        );
        assert!(
            BmsAction::Hold {
                target_soc: f64::INFINITY
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn bms_action_validate_accepts_valid() {
        assert!(BmsAction::Charge { rate_fraction: 0.5 }.validate().is_ok());
        assert!(BmsAction::Idle.validate().is_ok());
    }

    #[test]
    fn bms_time_window_validate_rejects_invalid() {
        let out_of_range_start = BmsTimeWindow {
            day: crate::DayFilter::Any,
            start_minute: 1440,
            end_minute: 1440,
        };
        assert!(out_of_range_start.validate().is_err());

        let out_of_range_end = BmsTimeWindow {
            day: crate::DayFilter::Any,
            start_minute: 0,
            end_minute: 1441,
        };
        assert!(out_of_range_end.validate().is_err());

        let zero_width = BmsTimeWindow {
            day: crate::DayFilter::Any,
            start_minute: 300,
            end_minute: 300,
        };
        assert!(zero_width.validate().is_err());
    }

    #[test]
    fn bms_time_window_validate_accepts_valid() {
        let normal = BmsTimeWindow {
            day: crate::DayFilter::Weekdays,
            start_minute: 0,
            end_minute: 360,
        };
        assert!(normal.validate().is_ok());

        let full_day = BmsTimeWindow {
            day: crate::DayFilter::Any,
            start_minute: 0,
            end_minute: 1440,
        };
        assert!(full_day.validate().is_ok());

        let wrapping = BmsTimeWindow {
            day: crate::DayFilter::Any,
            start_minute: 1320,
            end_minute: 360,
        };
        assert!(wrapping.validate().is_ok());
    }

    #[test]
    fn bms_mode_scheduled_validate_checks_time_windows() {
        let mode = BmsMode::Scheduled {
            windows: vec![BmsScheduleWindow {
                time_window: BmsTimeWindow {
                    day: crate::DayFilter::Any,
                    start_minute: 1500,
                    end_minute: 360,
                },
                action: BmsAction::Idle,
            }],
        };
        assert!(mode.validate().is_err());
    }

    // ── TARIFF-003: ChargingStrategy extensions ─────────────────────

    #[test]
    fn charging_strategy_v2h_serde() {
        let s = ChargingStrategy::V2H {
            discharge_threshold_soc: 0.8,
            min_soc: 0.2,
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: ChargingStrategy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn charging_strategy_v2g_serde() {
        let s = ChargingStrategy::V2G {
            min_soc: 0.2,
            max_export_w: 7.6,
            price_threshold: 0.15,
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: ChargingStrategy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn charging_strategy_solar_surplus_serde() {
        let s = ChargingStrategy::SolarSurplus {
            min_charge_rate_w: 1.4,
            departure_schedule: vec![
                DepartureConstraint {
                    day_filter: crate::DayFilter::Weekdays,
                    departure_minute: 450,
                    target_soc: 0.9,
                },
                DepartureConstraint {
                    day_filter: crate::DayFilter::Weekends,
                    departure_minute: 600,
                    target_soc: 0.7,
                },
            ],
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: ChargingStrategy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn charging_strategy_tou_aware_backward_compat() {
        let raw = r#"{"TouAware":{"target_soc":0.85}}"#;
        let decoded: ChargingStrategy = serde_json::from_str(raw).unwrap();
        assert_eq!(
            decoded,
            ChargingStrategy::TouAware {
                target_soc: 0.85,
                departure_schedule: vec![],
                charge_buffer_hours: 2.0,
            }
        );
    }

    #[test]
    fn charging_strategy_pre_departure_backward_compat() {
        let raw = r#"{"PreDeparture":{"target_soc":0.95}}"#;
        let decoded: ChargingStrategy = serde_json::from_str(raw).unwrap();
        assert_eq!(
            decoded,
            ChargingStrategy::PreDeparture {
                target_soc: 0.95,
                departure_schedule: vec![],
            }
        );
    }

    #[test]
    fn departure_constraint_serde() {
        use chrono::Weekday;
        let constraints = vec![
            DepartureConstraint {
                day_filter: crate::DayFilter::Weekdays,
                departure_minute: 480,
                target_soc: 0.9,
            },
            DepartureConstraint {
                day_filter: crate::DayFilter::Day(Weekday::Sat),
                departure_minute: 600,
                target_soc: 0.8,
            },
            DepartureConstraint {
                day_filter: crate::DayFilter::Any,
                departure_minute: 0,
                target_soc: 1.0,
            },
        ];
        for dc in &constraints {
            let json = serde_json::to_string(dc).unwrap();
            let back: DepartureConstraint = serde_json::from_str(&json).unwrap();
            assert_eq!(&back, dc);
        }
    }

    #[test]
    fn charging_strategy_tou_aware_with_departures() {
        let s = ChargingStrategy::TouAware {
            target_soc: 0.9,
            departure_schedule: vec![DepartureConstraint {
                day_filter: crate::DayFilter::Weekdays,
                departure_minute: 420,
                target_soc: 0.85,
            }],
            charge_buffer_hours: 3.0,
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: ChargingStrategy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn departure_constraint_validate_rejects_invalid() {
        let bad_minute = DepartureConstraint {
            day_filter: crate::DayFilter::Any,
            departure_minute: 1440,
            target_soc: 0.9,
        };
        assert!(bad_minute.validate().is_err());

        let bad_soc = DepartureConstraint {
            day_filter: crate::DayFilter::Any,
            departure_minute: 480,
            target_soc: 1.5,
        };
        assert!(bad_soc.validate().is_err());

        let nan_soc = DepartureConstraint {
            day_filter: crate::DayFilter::Any,
            departure_minute: 480,
            target_soc: f64::NAN,
        };
        assert!(nan_soc.validate().is_err());
    }

    #[test]
    fn departure_constraint_validate_accepts_valid() {
        let dc = DepartureConstraint {
            day_filter: crate::DayFilter::Weekdays,
            departure_minute: 420,
            target_soc: 0.9,
        };
        assert!(dc.validate().is_ok());

        let edge = DepartureConstraint {
            day_filter: crate::DayFilter::Any,
            departure_minute: 1439,
            target_soc: 1.0,
        };
        assert!(edge.validate().is_ok());
    }

    #[test]
    fn charging_strategy_validate_v2h_rejects_inverted_soc() {
        let s = ChargingStrategy::V2H {
            discharge_threshold_soc: 0.2,
            min_soc: 0.8,
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn charging_strategy_validate_v2h_accepts_valid() {
        let s = ChargingStrategy::V2H {
            discharge_threshold_soc: 0.8,
            min_soc: 0.2,
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn charging_strategy_validate_v2g_rejects_invalid() {
        let bad_kw = ChargingStrategy::V2G {
            min_soc: 0.2,
            max_export_w: -1.0,
            price_threshold: 0.15,
        };
        assert!(bad_kw.validate().is_err());

        let bad_price = ChargingStrategy::V2G {
            min_soc: 0.2,
            max_export_w: 7.0,
            price_threshold: f64::NAN,
        };
        assert!(bad_price.validate().is_err());
    }

    #[test]
    fn charging_strategy_validate_v2g_accepts_valid() {
        let s = ChargingStrategy::V2G {
            min_soc: 0.2,
            max_export_w: 7.6,
            price_threshold: 0.15,
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn charging_strategy_validate_solar_surplus_rejects_invalid() {
        let bad = ChargingStrategy::SolarSurplus {
            min_charge_rate_w: -1.0,
            departure_schedule: vec![],
        };
        assert!(bad.validate().is_err());

        let bad_nested = ChargingStrategy::SolarSurplus {
            min_charge_rate_w: 1.4,
            departure_schedule: vec![DepartureConstraint {
                day_filter: crate::DayFilter::Any,
                departure_minute: 1440,
                target_soc: 0.9,
            }],
        };
        assert!(bad_nested.validate().is_err());
    }

    #[test]
    fn charging_strategy_validate_solar_surplus_accepts_valid() {
        let s = ChargingStrategy::SolarSurplus {
            min_charge_rate_w: 1.4,
            departure_schedule: vec![DepartureConstraint {
                day_filter: crate::DayFilter::Weekdays,
                departure_minute: 420,
                target_soc: 0.9,
            }],
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn charging_strategy_validate_tou_aware_rejects_invalid_buffer() {
        let s = ChargingStrategy::TouAware {
            target_soc: 0.9,
            departure_schedule: vec![],
            charge_buffer_hours: -1.0,
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn charging_strategy_validate_nightly_rejects_invalid_hours() {
        let s = ChargingStrategy::Nightly {
            off_peak_start_hour: 25.0,
            off_peak_end_hour: 6.0,
            target_soc: 0.9,
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn charging_strategy_validate_accepts_all_variants() {
        let valid = vec![
            ChargingStrategy::Immediate { target_soc: 0.9 },
            ChargingStrategy::Nightly {
                off_peak_start_hour: 22.0,
                off_peak_end_hour: 6.0,
                target_soc: 0.9,
            },
            ChargingStrategy::LowSoc {
                threshold: 0.2,
                target_soc: 0.8,
            },
            ChargingStrategy::QuickThenWait { partial_soc: 0.5 },
            ChargingStrategy::PreDeparture {
                target_soc: 0.95,
                departure_schedule: vec![],
            },
            ChargingStrategy::TouAware {
                target_soc: 0.85,
                departure_schedule: vec![],
                charge_buffer_hours: 2.0,
            },
            ChargingStrategy::V2H {
                discharge_threshold_soc: 0.8,
                min_soc: 0.2,
            },
            ChargingStrategy::V2G {
                min_soc: 0.2,
                max_export_w: 7.6,
                price_threshold: 0.15,
            },
            ChargingStrategy::SolarSurplus {
                min_charge_rate_w: 1.4,
                departure_schedule: vec![],
            },
        ];
        for s in &valid {
            assert!(s.validate().is_ok(), "expected valid: {s:?}");
        }
    }

    #[test]
    fn charging_strategy_v2g_accepts_negative_price_threshold() {
        let s = ChargingStrategy::V2G {
            min_soc: 0.2,
            max_export_w: 7.0,
            price_threshold: -0.05,
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn charging_strategy_solar_surplus_backward_compat() {
        let raw = r#"{"SolarSurplus":{"min_charge_rate_w":1.4}}"#;
        let decoded: ChargingStrategy = serde_json::from_str(raw).unwrap();
        assert_eq!(
            decoded,
            ChargingStrategy::SolarSurplus {
                min_charge_rate_w: 1.4,
                departure_schedule: vec![],
            }
        );
    }

    #[test]
    fn operating_mode_numeric_codes_are_stable() {
        assert_eq!(OperatingMode::Off as u8, 0);
        assert_eq!(OperatingMode::Heating as u8, 1);
        assert_eq!(OperatingMode::Cooling as u8, 2);
        assert_eq!(OperatingMode::Defrost as u8, 3);
        assert_eq!(OperatingMode::Standby as u8, 4);
        assert_eq!(OperatingMode::Charging as u8, 5);
        assert_eq!(OperatingMode::Discharging as u8, 6);
        assert_eq!(OperatingMode::HeatingHP as u8, 7);
        assert_eq!(OperatingMode::HeatingER as u8, 8);
        assert_eq!(OperatingMode::HeatingHPAndER as u8, 9);
        assert_eq!(OperatingMode::HeatPumpWH as u8, 10);
        assert_eq!(OperatingMode::BackupElement as u8, 11);
        assert_eq!(OperatingMode::On as u8, 12);
    }

    #[test]
    fn operating_mode_as_code_returns_f64_discriminant() {
        assert_eq!(OperatingMode::Off.as_code(), 0.0);
        assert_eq!(OperatingMode::Heating.as_code(), 1.0);
        assert_eq!(OperatingMode::BackupElement.as_code(), 11.0);
    }

    #[test]
    fn electric_power_consumption_rejects_negative() {
        assert!(ElectricPower::consumption(-1.0).is_err());
        assert!(ElectricPower::consumption(f64::NAN).is_err());
        assert!(ElectricPower::consumption(f64::INFINITY).is_err());
        assert!(ElectricPower::consumption(0.0).is_ok());
        assert!(ElectricPower::consumption(5.0).is_ok());
    }

    #[test]
    fn electric_power_generation_rejects_negative() {
        assert!(ElectricPower::generation(-0.001).is_err());
        assert!(ElectricPower::generation(0.0).is_ok());
    }

    #[test]
    fn electric_power_bidirectional_rejects_non_finite() {
        assert!(ElectricPower::bidirectional(f64::NAN).is_err());
        assert!(ElectricPower::bidirectional(-5.0).is_ok());
        assert!(ElectricPower::bidirectional(5.0).is_ok());
    }

    #[test]
    fn electric_power_net_consumption_kw_signs() {
        assert_eq!(ElectricPower::Consumption(3.0).net_consumption_w(), 3.0);
        assert_eq!(ElectricPower::Generation(3.0).net_consumption_w(), -3.0);
        assert_eq!(ElectricPower::Bidirectional(-2.0).net_consumption_w(), -2.0);
    }

    #[test]
    fn soc_try_from_rejects_out_of_range() {
        assert!(Soc::try_from(1.5).is_err());
        assert!(Soc::try_from(-0.1).is_err());
        assert!(Soc::try_from(f64::NAN).is_err());
        assert!(Soc::try_from(0.0).is_ok());
        assert!(Soc::try_from(1.0).is_ok());
        assert!(Soc::try_from(0.5).is_ok());
    }

    #[test]
    fn soc_get_round_trips() {
        let soc = Soc::try_from(0.75).unwrap();
        assert_eq!(soc.get(), 0.75);
    }

    #[test]
    fn core_capabilities_round_trips_through_json() {
        let caps = CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_SOC;
        let json = serde_json::to_string(&caps).expect("serialize CoreCapabilities");
        let decoded: CoreCapabilities =
            serde_json::from_str(&json).expect("deserialize CoreCapabilities");
        assert_eq!(decoded, caps);
    }

    #[test]
    fn core_output_default_has_no_fields_set() {
        let out = CoreOutput::default();
        assert!(out.flows.electric_w.is_none());
        assert!(out.flows.fuel_w.is_none());
        assert!(out.flows.reactive_power_var.is_none());
        assert!(out.flows.thermal_output_w.is_none());
        assert!(out.flows.sensible_cooling_w.is_none());
        assert!(out.flows.latent_cooling_w.is_none());
        assert!(out.state.operating_mode.is_none());
        assert!(out.state.soc.is_none());
        assert!(out.state.speed_index.is_none());
        assert!(out.state.setpoint_c.is_none());
        assert!(out.performance.cop.is_none());
        assert!(out.performance.main_power_w.is_none());
    }

    #[test]
    fn core_output_round_trips_through_json() {
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(3.5)),
                reactive_power_var: Some(200.0),
                fuel_w: None,
                thermal_output_w: Some(8500.0),
                sensible_cooling_w: Some(-6000.0),
                latent_cooling_w: Some(-2500.0),
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Heating),
                soc: Some(Soc::try_from(0.8).unwrap()),
                speed_index: Some(2),
                setpoint_c: Some(21.0),
            },
            performance: CorePerformance {
                cop: Some(3.5),
                main_power_w: Some(2.1),
            },
        };
        let json = serde_json::to_string(&out).expect("serialize");
        let decoded: CoreOutput = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, out);
    }

    #[test]
    fn soc_rejects_nan() {
        assert!(Soc::try_from(f64::NAN).is_err());
    }

    #[test]
    fn soc_rejects_infinity() {
        assert!(Soc::try_from(f64::INFINITY).is_err());
    }

    #[test]
    fn electric_power_consumption_rejects_nan() {
        assert!(ElectricPower::consumption(f64::NAN).is_err());
    }

    #[test]
    fn electric_power_consumption_rejects_infinity() {
        assert!(ElectricPower::consumption(f64::INFINITY).is_err());
    }

    #[test]
    fn electric_power_generation_rejects_nan() {
        assert!(ElectricPower::generation(f64::NAN).is_err());
    }

    #[test]
    fn core_capabilities_bit_values_are_stable() {
        assert_eq!(CoreCapabilities::ELECTRIC.bits(), 1u16);
        assert_eq!(CoreCapabilities::REACTIVE.bits(), 2u16);
        assert_eq!(CoreCapabilities::FUEL.bits(), 4u16);
        assert_eq!(CoreCapabilities::HAS_SOC.bits(), 8u16);
        assert_eq!(CoreCapabilities::HAS_MODE.bits(), 16u16);
        assert_eq!(CoreCapabilities::THERMAL.bits(), 32u16);
        assert_eq!(CoreCapabilities::HAS_SPEED.bits(), 64u16);
        assert_eq!(CoreCapabilities::HAS_SETPOINT.bits(), 128u16);
        assert_eq!(CoreCapabilities::HAS_COP.bits(), 256u16);
    }

    #[test]
    fn validate_core_contract_accepts_matching_capabilities() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(1),
            name: "Validator Happy Path".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::FUEL
                | CoreCapabilities::HAS_SOC
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                reactive_power_var: Some(-500.0),
                fuel_w: Some(FuelPower {
                    fuel_type: FuelType::Gas,
                    consumption_w: 500.0,
                }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Standby),
                soc: Some(Soc::try_from(0.5).expect("valid SOC")),
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        assert!(validate_core_contract(&desc, &out).is_ok());
    }

    #[test]
    fn validate_core_contract_rejects_missing_declared_fields() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(2),
            name: "Validator Failure".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput::default();
        let err = validate_core_contract(&desc, &out).expect_err("missing fields must error");
        let msg = err.to_string();
        assert!(msg.contains("flows.electric_w"));
        assert!(msg.contains("flows.reactive_power_var"));
        assert!(msg.contains("state.operating_mode"));
    }

    #[test]
    fn validate_core_contract_rejects_undeclared_populated_fields() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(3),
            name: "Validator Unexpected Fields".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.5)),
                reactive_power_var: Some(200.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Standby),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        let err = validate_core_contract(&desc, &out)
            .expect_err("undeclared but populated fields must error");
        let msg = err.to_string();
        assert!(msg.contains("flows.reactive_power_var"));
        assert!(msg.contains("state.operating_mode"));
    }

    #[test]
    fn validate_core_contract_rejects_reactive_without_electric() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(4),
            name: "Validator Reactive Only".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::REACTIVE,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: None,
                reactive_power_var: Some(100.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState::default(),
            performance: CorePerformance::default(),
        };

        let err = validate_core_contract(&desc, &out)
            .expect_err("reactive capability without electric must error");
        assert!(
            err.to_string().contains("REACTIVE requires ELECTRIC"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_rejects_reactive_flow_without_electric_flow() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(5),
            name: "Validator Reactive Missing Electric Flow".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: None,
                reactive_power_var: Some(100.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState::default(),
            performance: CorePerformance::default(),
        };

        let err = validate_core_contract(&desc, &out)
            .expect_err("reactive flow without electric flow must error");
        assert!(
            err.to_string()
                .contains("flows.reactive_power_var requires flows.electric_w"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_rejects_nan() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(6),
            name: "Validator NaN".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::THERMAL,
            telemetry_fields: vec![],
            zone_type: None,
        };
        let out = CoreOutput {
            flows: CoreFlows {
                thermal_output_w: Some(f64::NAN),
                ..Default::default()
            },
            ..Default::default()
        };
        let err =
            validate_core_contract(&desc, &out).expect_err("NaN in thermal_output_w must error");
        let msg = err.to_string();
        assert!(
            msg.contains("non-finite value in flows.thermal_output_w"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn validate_core_contract_rejects_infinity() {
        let desc = EquipmentDescriptor {
            id: EquipmentId(7),
            name: "Validator Infinity".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::THERMAL | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: vec![],
            zone_type: None,
        };

        let out_inf = CoreOutput {
            flows: CoreFlows {
                thermal_output_w: Some(f64::INFINITY),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out_inf)
            .expect_err("INFINITY in thermal_output_w must error");
        let msg = err.to_string();
        assert!(
            msg.contains("non-finite value in flows.thermal_output_w"),
            "unexpected error: {msg}"
        );

        let out_neg_inf = CoreOutput {
            flows: CoreFlows {
                thermal_output_w: Some(1000.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(f64::NEG_INFINITY),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out_neg_inf)
            .expect_err("NEG_INFINITY in setpoint_c must error");
        let msg = err.to_string();
        assert!(
            msg.contains("non-finite value in state.setpoint_c"),
            "unexpected error: {msg}"
        );
    }

    fn mode_flow_test_descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(8),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    fn battery_test_descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(9),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_MODE,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    #[test]
    fn validate_core_contract_rejects_active_mode_zero_power() {
        let desc = mode_flow_test_descriptor("Active Zero");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.0)),
                thermal_output_w: Some(0.0),
                fuel_w: None,
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Heating),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("active mode with zero flows must error");
        assert!(
            err.to_string().contains("active") && err.to_string().contains("zero flows"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn validate_core_contract_rejects_off_mode_with_power() {
        let desc = mode_flow_test_descriptor("Off With Power");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(0.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Off),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("Off mode with non-zero electric must error");
        assert!(
            err.to_string().contains("Off") && err.to_string().contains("non-zero"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn validate_core_contract_rejects_cooling_with_positive_thermal() {
        let desc = mode_flow_test_descriptor("Cooling With Heat");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(1000.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Cooling),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("Cooling mode with positive thermal must error");
        assert!(
            err.to_string().contains("Cooling") || err.to_string().contains("heating"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn validate_core_contract_allows_heating_with_positive_thermal() {
        let desc = mode_flow_test_descriptor("Heating OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(1000.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Heating),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("heating with positive thermal must pass");
    }

    #[test]
    fn validate_core_contract_rejects_charging_with_generation() {
        let desc = battery_test_descriptor("Charge Gen Conflict");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Generation(1.0)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Charging),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("Charging mode with Generation must error");
        assert!(
            err.to_string().contains("Charging") && err.to_string().contains("generation"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn validate_core_contract_rejects_discharging_with_consumption() {
        let desc = battery_test_descriptor("Discharge Consume Conflict");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Discharging),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("Discharging mode with Consumption must error");
        assert!(
            err.to_string().contains("Discharging") && err.to_string().contains("consumption"),
            "unexpected error: {err}",
        );
    }

    #[test]
    fn validate_core_contract_allows_charging_with_consumption() {
        let desc = battery_test_descriptor("Charge OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Charging),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("Charging with Consumption must pass");
    }

    #[test]
    fn validate_core_contract_allows_discharging_with_generation() {
        let desc = battery_test_descriptor("Discharge OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Generation(1.0)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Discharging),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("Discharging with Generation must pass");
    }

    #[test]
    fn validate_core_contract_allows_standby_with_small_power() {
        let desc = battery_test_descriptor("Standby OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.001)),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Standby),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("Standby with small electric draw must pass");
    }

    #[test]
    fn validate_core_contract_allows_defrost_with_positive_thermal() {
        let desc = mode_flow_test_descriptor("Defrost OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(500.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Defrost),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("Defrost with positive thermal must pass");
    }

    #[test]
    fn validate_core_contract_allows_on_mode_with_positive_thermal() {
        let desc = mode_flow_test_descriptor("On OK");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(800.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::On),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_core_contract(&desc, &out).expect("On mode with positive thermal must pass");
    }

    fn range_test_descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(8),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SETPOINT
                | CoreCapabilities::HAS_COP,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    #[test]
    fn validate_core_contract_rejects_negative_cop() {
        let desc = range_test_descriptor("Negative COP");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(3000.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(-2.3),
                ..Default::default()
            },
        };
        let err = validate_core_contract(&desc, &out).expect_err("negative COP must be rejected");
        assert!(
            err.to_string()
                .contains("performance.cop=-2.3 must be >= 0.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_allows_zero_cop() {
        let desc = range_test_descriptor("Zero COP");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(3000.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(0.0),
                ..Default::default()
            },
        };
        validate_core_contract(&desc, &out)
            .expect("zero COP must be allowed (equipment off / in transition)");
    }

    #[test]
    fn validate_core_contract_rejects_negative_main_power() {
        let desc = range_test_descriptor("Negative Main Power");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(3000.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(3.0),
                main_power_w: Some(-1.0),
            },
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("negative main_power_w must be rejected");
        assert!(
            err.to_string()
                .contains("performance.main_power_w=-1 must be >= 0.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_rejects_positive_sensible_cooling() {
        let desc = range_test_descriptor("Positive Sensible");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(-3000.0),
                sensible_cooling_w: Some(500.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(3.0),
                ..Default::default()
            },
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("positive sensible_cooling_w must be rejected");
        assert!(
            err.to_string()
                .contains("flows.sensible_cooling_w=500 must be <= 0.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_rejects_positive_latent_cooling() {
        let desc = range_test_descriptor("Positive Latent");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(-3000.0),
                latent_cooling_w: Some(300.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(3.0),
                ..Default::default()
            },
        };
        let err = validate_core_contract(&desc, &out)
            .expect_err("positive latent_cooling_w must be rejected");
        assert!(
            err.to_string()
                .contains("flows.latent_cooling_w=300 must be <= 0.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_core_contract_allows_valid_ranges_at_boundaries() {
        let desc = range_test_descriptor("Valid Boundaries");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(100_000.0),
                sensible_cooling_w: Some(0.0),
                latent_cooling_w: Some(0.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(80.0),
                ..Default::default()
            },
            performance: CorePerformance {
                // 20.0 is the inclusive upper edge of the COP plausibility band.
                cop: Some(20.0),
                main_power_w: Some(0.0),
            },
        };
        validate_core_contract(&desc, &out).expect("valid ranges at boundaries must pass");
    }

    #[test]
    fn validate_core_contract_allows_implausibly_high_cop() {
        // COP > 20 is implausible (warn-level diagnostic) but not physically
        // impossible - validation must pass.
        let desc = range_test_descriptor("High COP");
        let out = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.0)),
                thermal_output_w: Some(3000.0),
                ..Default::default()
            },
            state: CoreState {
                setpoint_c: Some(20.0),
                ..Default::default()
            },
            performance: CorePerformance {
                cop: Some(25.0),
                ..Default::default()
            },
        };
        validate_core_contract(&desc, &out).expect("implausibly high COP must warn, not reject");
    }

    /// Minimal electric-equipment descriptor for port/core consistency tests.
    fn consistency_test_descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(9),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    fn accumulator(load_w: f64, generation_w: f64, reactive_var: f64) -> ElectricalAccumulator {
        // The `observe` feature adds electrical_contribution_count to
        // ElectricalAccumulator, so the two builds need different literals.
        #[cfg(feature = "observe")]
        {
            ElectricalAccumulator {
                load_power_w: load_w,
                generation_power_w: generation_w,
                reactive_power_var: reactive_var,
                switchover_unserved_w: 0.0,
                electrical_contribution_count: 0,
            }
        }
        #[cfg(not(feature = "observe"))]
        {
            ElectricalAccumulator {
                load_power_w: load_w,
                generation_power_w: generation_w,
                reactive_power_var: reactive_var,
                switchover_unserved_w: 0.0,
            }
        }
    }

    fn electric_core_output(electric_w: ElectricPower, reactive_var: Option<f64>) -> CoreOutput {
        CoreOutput {
            flows: CoreFlows {
                electric_w: Some(electric_w),
                reactive_power_var: reactive_var,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn port_core_consistency_accepts_agreeing_consumption_and_reactive() {
        let desc = consistency_test_descriptor("Agreeing Load");
        let co = electric_core_output(ElectricPower::Consumption(2500.0), Some(0.75));
        // Pre-existing bus state from earlier equipment must not matter.
        let pre = accumulator(1200.0, -400.0, -0.1);
        let post = accumulator(1200.0 + 2500.0, -400.0, -0.1 + 0.75);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
    }

    #[test]
    fn port_core_consistency_accepts_agreeing_generation() {
        let desc = consistency_test_descriptor("Agreeing Source");
        let co = electric_core_output(ElectricPower::Generation(3000.0), Some(-0.5));
        let pre = accumulator(500.0, 0.0, 0.2);
        let post = accumulator(500.0, -3000.0, 0.2 - 0.5);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
    }

    #[test]
    fn port_core_consistency_excludes_switchover_unserved_power() {
        let desc = consistency_test_descriptor("Transfer Load");
        let co = electric_core_output(ElectricPower::Consumption(1500.0), Some(0.0));
        let pre = accumulator(0.0, 0.0, 0.0);
        let mut post = accumulator(1500.0, 0.0, 0.0);
        post.switchover_unserved_w = 30.0;
        assert!(
            validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok(),
            "unserved transfer power is not a served port/core contribution"
        );
    }

    #[test]
    fn port_core_consistency_accepts_bidirectional_both_signs() {
        let desc = consistency_test_descriptor("Battery");
        // Charging: positive W lands in the load accumulator.
        let co = electric_core_output(ElectricPower::Bidirectional(4000.0), None);
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(4000.0, 0.0, 0.0);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
        // Discharging: negative W lands in the generation accumulator.
        let co = electric_core_output(ElectricPower::Bidirectional(-4000.0), None);
        let post = accumulator(0.0, -4000.0, 0.0);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
    }

    #[test]
    fn port_core_consistency_rejects_none_reactive_with_nonzero_port_reactive() {
        // The water-heater bug class: equipment pushes reactive power at the
        // port while reporting flows.reactive_power_var = None.
        let desc = consistency_test_descriptor("Divergent Water Heater");
        let co = electric_core_output(ElectricPower::Consumption(4500.0), None);
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(4500.0, 0.0, 1.1);
        let err = validate_port_core_electrical_consistency(&desc, &co, pre, &post)
            .expect_err("nonzero port reactive with None CoreOutput must error");
        let msg = err.to_string();
        assert!(
            msg.contains("flows.reactive_power_var is None"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("Divergent Water Heater"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn port_core_consistency_rejects_reactive_value_disagreement() {
        let desc = consistency_test_descriptor("Sign-Flipped Q");
        // PV-style bug: CoreOutput reports +Q while the port received -Q.
        let co = electric_core_output(ElectricPower::Generation(3000.0), Some(0.9));
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(0.0, -3000.0, -0.9);
        let err = validate_port_core_electrical_consistency(&desc, &co, pre, &post)
            .expect_err("sign-flipped reactive must error");
        assert!(
            err.to_string().contains("port reactive delta"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn port_core_consistency_rejects_sign_flipped_generation() {
        let desc = consistency_test_descriptor("Backwards PV");
        let co = electric_core_output(ElectricPower::Generation(2000.0), None);
        // Bug: generation pushed with positive sign, so it landed in the load
        // accumulator instead of the generation accumulator.
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(2000.0, 0.0, 0.0);
        let err = validate_port_core_electrical_consistency(&desc, &co, pre, &post)
            .expect_err("sign-flipped generation must error");
        assert!(
            err.to_string().contains("Generation(2000 W)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn port_core_consistency_rejects_consumption_missing_from_port() {
        let desc = consistency_test_descriptor("Ghost Load");
        let co = electric_core_output(ElectricPower::Consumption(1.5), None);
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(0.0, 0.0, 0.0);
        assert!(
            validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_err(),
            "CoreOutput consumption with no port contribution must error"
        );
    }

    #[test]
    fn port_core_consistency_rejects_port_contribution_without_core_electric() {
        let desc = consistency_test_descriptor("Undeclared Load");
        let co = CoreOutput::default();
        let pre = accumulator(0.0, 0.0, 0.0);
        let post = accumulator(300.0, 0.0, 0.0);
        let err = validate_port_core_electrical_consistency(&desc, &co, pre, &post)
            .expect_err("port contribution with electric_w None must error");
        assert!(
            err.to_string().contains("flows.electric_w is None"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn port_core_consistency_tolerance_boundary() {
        let desc = consistency_test_descriptor("Tolerance Probe");
        let pre = accumulator(0.0, 0.0, 0.0);

        // 10 kW load: tolerance is 1e-6 relative -> 0.01 W. A 0.005 W skew
        // passes; a 0.05 W skew fails.
        let co = electric_core_output(ElectricPower::Consumption(10_000.0), None);
        let post = accumulator(10_000.0 + 0.005, 0.0, 0.0);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
        let post = accumulator(10_000.0 + 0.05, 0.0, 0.0);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_err());

        // Reactive near zero: tolerance floor is 1e-6 absolute.
        let co = electric_core_output(ElectricPower::Consumption(10_000.0), Some(0.0));
        let post = accumulator(10_000.0, 0.0, 5e-7);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_ok());
        let post = accumulator(10_000.0, 0.0, 5e-6);
        assert!(validate_port_core_electrical_consistency(&desc, &co, pre, &post).is_err());
    }

    #[test]
    fn core_capabilities_serde_format_is_pinned() {
        assert_eq!(
            serde_json::to_string(&CoreCapabilities::ELECTRIC).unwrap(),
            "\"ELECTRIC\""
        );
    }

    #[test]
    fn operating_mode_try_from_u8_round_trip() {
        for v in 0u8..=12 {
            let mode = OperatingMode::try_from(v).expect("valid discriminant");
            assert_eq!(mode as u8, v);
        }
        assert!(OperatingMode::try_from(13).is_err());
        assert!(OperatingMode::try_from(255).is_err());
    }

    #[test]
    fn soc_default_is_zero() {
        assert_eq!(Soc::default().get(), 0.0);
    }

    #[test]
    fn fuel_power_new_validates() {
        assert!(FuelPower::new(FuelType::Gas, 100.0).is_ok());
        assert!(FuelPower::new(FuelType::Gas, 0.0).is_ok());
        assert!(FuelPower::new(FuelType::Gas, -1.0).is_err());
        assert!(FuelPower::new(FuelType::Gas, f64::NAN).is_err());
        assert!(FuelPower::new(FuelType::Gas, f64::INFINITY).is_err());
    }

    /// Rejection cases not covered by the variant-specific tests above:
    /// non-finite fractions, `QuickThenWait`'s `partial_soc` bounds, `LowSoc`'s
    /// `target_soc` bound, and an invalid constraint nested inside a
    /// `PreDeparture` schedule. A value that parses as JSON but lies outside
    /// its physical domain must not reach the simulation, where it would
    /// silently distort charge decisions.
    #[test]
    fn charging_strategy_validate_rejects_out_of_domain_values() {
        let bad: Vec<ChargingStrategy> = vec![
            ChargingStrategy::Immediate {
                target_soc: f64::NAN,
            },
            ChargingStrategy::QuickThenWait { partial_soc: -0.1 },
            ChargingStrategy::QuickThenWait { partial_soc: 1.5 },
            ChargingStrategy::Nightly {
                off_peak_start_hour: f64::NAN,
                off_peak_end_hour: 6.0,
                target_soc: 0.9,
            },
            ChargingStrategy::LowSoc {
                threshold: 0.3,
                target_soc: 1.1,
            },
            ChargingStrategy::PreDeparture {
                target_soc: 0.9,
                departure_schedule: vec![DepartureConstraint {
                    day_filter: crate::DayFilter::Any,
                    departure_minute: 480,
                    target_soc: 2.0,
                }],
            },
        ];

        for strategy in bad {
            assert!(
                strategy.validate().is_err(),
                "out-of-domain strategy must fail validation: {strategy:?}"
            );
        }
    }

    /// Boundary values are valid: 0.0 and 1.0 fractions, an hour just under
    /// 24, a zero charge buffer, and `V2H`'s `min_soc` exactly equal to its
    /// `discharge_threshold_soc` must all pass so validation cannot reject a
    /// legitimate configuration. The acceptance tests above use only
    /// mid-range values.
    #[test]
    fn charging_strategy_validate_accepts_boundary_valid_values() {
        let good: Vec<ChargingStrategy> = vec![
            ChargingStrategy::Immediate { target_soc: 0.0 },
            ChargingStrategy::Immediate { target_soc: 1.0 },
            ChargingStrategy::QuickThenWait { partial_soc: 1.0 },
            ChargingStrategy::Nightly {
                off_peak_start_hour: 23.999,
                off_peak_end_hour: 0.0,
                target_soc: 1.0,
            },
            ChargingStrategy::LowSoc {
                threshold: 0.0,
                target_soc: 1.0,
            },
            ChargingStrategy::TouAware {
                target_soc: 1.0,
                departure_schedule: vec![],
                charge_buffer_hours: 0.0,
            },
            ChargingStrategy::SolarSurplus {
                min_charge_rate_w: 0.0,
                departure_schedule: vec![],
            },
            ChargingStrategy::V2H {
                discharge_threshold_soc: 0.5,
                min_soc: 0.5,
            },
            ChargingStrategy::V2G {
                min_soc: 1.0,
                max_export_w: 0.0,
                price_threshold: 0.0,
            },
        ];

        for strategy in good {
            assert!(
                strategy.validate().is_ok(),
                "boundary-valid strategy must pass validation: {strategy:?}"
            );
        }
    }

    /// `PlugInPolicy::validate` has no direct test elsewhere (only indirect
    /// coverage through EV init): pin the threshold bounds and the
    /// non-finite rejection.
    #[test]
    fn plug_in_policy_validate_bounds_threshold() {
        assert!(PlugInPolicy::Always.validate().is_ok());
        assert!(PlugInPolicy::LowSoc { threshold: 0.0 }.validate().is_ok());
        assert!(PlugInPolicy::LowSoc { threshold: 1.0 }.validate().is_ok());
        assert!(PlugInPolicy::LowSoc { threshold: 1.5 }.validate().is_err());
        assert!(
            PlugInPolicy::LowSoc {
                threshold: f64::NAN
            }
            .validate()
            .is_err()
        );
    }

    fn equipment_error_message(err: HaresError) -> String {
        match err {
            HaresError::Equipment(message) => message,
            other => panic!("expected Equipment error, got {other:?}"),
        }
    }

    fn invalid_state_error_message(err: HaresError) -> String {
        match err {
            HaresError::InvalidState(message) => message,
            other => panic!("expected InvalidState error, got {other:?}"),
        }
    }

    fn core_validation_descriptor(
        name: &str,
        core_capabilities: CoreCapabilities,
    ) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(77),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    fn core_output_with_capabilities(present: CoreCapabilities) -> CoreOutput {
        CoreOutput {
            flows: CoreFlows {
                electric_w: present
                    .contains(CoreCapabilities::ELECTRIC)
                    .then_some(ElectricPower::Consumption(1.0)),
                reactive_power_var: present.contains(CoreCapabilities::REACTIVE).then_some(0.0),
                fuel_w: present
                    .contains(CoreCapabilities::FUEL)
                    .then_some(FuelPower {
                        fuel_type: FuelType::Gas,
                        consumption_w: 1.0,
                    }),
                thermal_output_w: present.contains(CoreCapabilities::THERMAL).then_some(0.0),
                ..Default::default()
            },
            state: CoreState {
                operating_mode: present
                    .contains(CoreCapabilities::HAS_MODE)
                    .then_some(OperatingMode::Standby),
                soc: present
                    .contains(CoreCapabilities::HAS_SOC)
                    .then(|| Soc::try_from(0.5).expect("valid soc")),
                speed_index: present.contains(CoreCapabilities::HAS_SPEED).then_some(0),
                setpoint_c: present
                    .contains(CoreCapabilities::HAS_SETPOINT)
                    .then_some(20.0),
            },
            performance: CorePerformance {
                cop: present.contains(CoreCapabilities::HAS_COP).then_some(3.0),
                main_power_w: Some(1.0),
            },
        }
    }

    fn core_contract_error_prefix(desc: &EquipmentDescriptor) -> String {
        format!(
            "core_output contract violation for '{}' ({:?}): ",
            desc.name, desc.core_capabilities
        )
    }

    #[test]
    fn core_contract_accepts_every_consistent_capability_subset() {
        for raw in 0u16..512 {
            let caps = CoreCapabilities::from_bits_retain(raw);
            let desc = core_validation_descriptor("Subset", caps);
            let out = core_output_with_capabilities(caps);
            if caps.contains(CoreCapabilities::REACTIVE)
                && !caps.contains(CoreCapabilities::ELECTRIC)
            {
                let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
                    .expect_err("REACTIVE without ELECTRIC must be rejected");
                assert_eq!(
                    equipment_error_message(err),
                    format!(
                        "{}REACTIVE requires ELECTRIC",
                        core_contract_error_prefix(&desc)
                    )
                );
                continue;
            }
            let mut warnings = Vec::new();
            super::validate_core_contract(&desc, &out, &mut warnings)
                .unwrap_or_else(|err| panic!("caps {caps:?} should validate: {err}"));
            assert!(warnings.is_empty(), "caps {caps:?} should emit no warning");
        }
    }

    #[test]
    fn core_contract_packed_presence_mask_matches_every_capability_bit() {
        let bits = [
            (CoreCapabilities::ELECTRIC, "flows.electric_w"),
            (CoreCapabilities::REACTIVE, "flows.reactive_power_var"),
            (CoreCapabilities::FUEL, "flows.fuel_w"),
            (CoreCapabilities::HAS_SOC, "state.soc"),
            (CoreCapabilities::HAS_MODE, "state.operating_mode"),
            (CoreCapabilities::THERMAL, "flows.thermal_output_w"),
            (CoreCapabilities::HAS_SPEED, "state.speed_index"),
            (CoreCapabilities::HAS_SETPOINT, "state.setpoint_c"),
            (CoreCapabilities::HAS_COP, "performance.cop"),
        ];

        for (bit, field_name) in bits {
            let context = if bit == CoreCapabilities::REACTIVE {
                CoreCapabilities::ELECTRIC
            } else {
                CoreCapabilities::empty()
            };
            let declared = context | bit;

            // Declared and populated is accepted.
            let desc = core_validation_descriptor("Presence", declared);
            let out = core_output_with_capabilities(declared);
            super::validate_core_contract(&desc, &out, &mut Vec::new())
                .unwrap_or_else(|err| panic!("{field_name} present should pass: {err}"));

            // Declared but absent is missing, except HAS_COP.
            let desc = core_validation_descriptor("Presence", declared);
            let out = core_output_with_capabilities(context);
            if bit == CoreCapabilities::HAS_COP {
                super::validate_core_contract(&desc, &out, &mut Vec::new())
                    .expect("COP may be absent even when HAS_COP is declared");
            } else {
                let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
                    .expect_err("declared field absent must be rejected");
                assert_eq!(
                    equipment_error_message(err),
                    format!("{}missing {field_name}", core_contract_error_prefix(&desc))
                );
            }

            // Undeclared but populated is unexpected.
            let desc = core_validation_descriptor("Presence", context);
            let out = core_output_with_capabilities(declared);
            let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
                .expect_err("undeclared field populated must be rejected");
            assert_eq!(
                equipment_error_message(err),
                format!(
                    "{}undeclared fields populated: {field_name}",
                    core_contract_error_prefix(&desc)
                )
            );
        }
    }

    #[test]
    fn core_contract_combined_missing_and_unexpected_names_both_in_order() {
        let desc = core_validation_descriptor(
            "Combined Presence",
            CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_SOC,
        );
        let out =
            core_output_with_capabilities(CoreCapabilities::HAS_SOC | CoreCapabilities::HAS_MODE);
        let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
            .expect_err("combined missing and unexpected must be rejected");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{}missing flows.electric_w; undeclared fields populated: state.operating_mode",
                core_contract_error_prefix(&desc)
            )
        );
    }

    #[test]
    fn core_contract_non_finite_precedes_physical_range_errors() {
        let caps = CoreCapabilities::ELECTRIC
            | CoreCapabilities::REACTIVE
            | CoreCapabilities::THERMAL
            | CoreCapabilities::HAS_SETPOINT
            | CoreCapabilities::HAS_COP;
        let desc = core_validation_descriptor("Non-Finite Precedence", caps);
        let fields = [
            "flows.reactive_power_var",
            "flows.thermal_output_w",
            "flows.sensible_cooling_w",
            "flows.latent_cooling_w",
            "state.setpoint_c",
            "performance.cop",
            "performance.main_power_w",
        ];

        for field_name in fields {
            for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let mut out = core_output_with_capabilities(caps);
                match field_name {
                    "flows.reactive_power_var" => {
                        out.flows.reactive_power_var = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    "flows.thermal_output_w" => {
                        out.flows.thermal_output_w = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    "flows.sensible_cooling_w" => {
                        out.flows.sensible_cooling_w = Some(non_finite);
                        out.flows.latent_cooling_w = Some(10.0);
                    }
                    "flows.latent_cooling_w" => {
                        out.flows.latent_cooling_w = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    "state.setpoint_c" => {
                        out.state.setpoint_c = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    "performance.cop" => {
                        out.performance.cop = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    "performance.main_power_w" => {
                        out.performance.main_power_w = Some(non_finite);
                        out.flows.sensible_cooling_w = Some(10.0);
                    }
                    _ => unreachable!(),
                }
                let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
                    .expect_err("non-finite value must be rejected");
                assert_eq!(
                    equipment_error_message(err),
                    format!(
                        "{}non-finite value in {field_name}={non_finite}",
                        core_contract_error_prefix(&desc)
                    )
                );
            }
        }
    }

    #[test]
    fn core_contract_reports_exact_range_error_messages() {
        let caps = CoreCapabilities::ELECTRIC
            | CoreCapabilities::THERMAL
            | CoreCapabilities::HAS_SETPOINT
            | CoreCapabilities::HAS_COP;
        let desc = core_validation_descriptor("Range Exact", caps);
        let prefix = core_contract_error_prefix(&desc);

        let mut out = core_output_with_capabilities(caps);
        out.performance.cop = Some(-2.5);
        let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
            .expect_err("negative COP must be rejected");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{prefix}performance.cop=-2.5 must be >= 0.0; negative COP is physically \
                 impossible (COP = Q_thermal / W_electric, both ≥ 0 per AHRI 210/240-2023 §6.2)"
            )
        );

        let mut out = core_output_with_capabilities(caps);
        out.performance.main_power_w = Some(-1.0);
        let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
            .expect_err("negative main power must be rejected");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{prefix}performance.main_power_w=-1 must be >= 0.0; negative main power is \
                 physically impossible"
            )
        );

        let mut out = core_output_with_capabilities(caps);
        out.flows.sensible_cooling_w = Some(500.0);
        let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
            .expect_err("positive sensible cooling must be rejected");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{prefix}flows.sensible_cooling_w=500 must be <= 0.0; positive sensible cooling \
                 violates the sign convention (negative = heat removed from zone)"
            )
        );

        let mut out = core_output_with_capabilities(caps);
        out.flows.latent_cooling_w = Some(300.0);
        let err = super::validate_core_contract(&desc, &out, &mut Vec::new())
            .expect_err("positive latent cooling must be rejected");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{prefix}flows.latent_cooling_w=300 must be <= 0.0; positive latent cooling \
                 violates the sign convention (negative = moisture condensed from zone)"
            )
        );
    }

    #[test]
    fn core_contract_warnings_keep_exact_text_and_order() {
        let caps = CoreCapabilities::ELECTRIC
            | CoreCapabilities::THERMAL
            | CoreCapabilities::HAS_SETPOINT
            | CoreCapabilities::HAS_COP;
        let desc = core_validation_descriptor("Multi Warning", caps);
        let mut out = core_output_with_capabilities(caps);
        out.performance.cop = Some(25.0);
        out.state.setpoint_c = Some(90.0);
        out.flows.thermal_output_w = Some(200_000.0);
        let mut warnings = Vec::new();
        super::validate_core_contract(&desc, &out, &mut warnings)
            .expect("plausibility crossings warn rather than reject");
        let messages: Vec<&str> = warnings.iter().map(|w| w.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "performance.cop=25 exceeds the plausible bound of 20.0 for residential \
                 vapor-compression equipment; may indicate an inverted EIR curve or a \
                 percent-as-ratio bug",
                "state.setpoint_c=90 °C outside plausible residential HVAC range [-50, 80]",
                "flows.thermal_output_w=200000 W outside residential plausibility range \
                 [-100, 100] kW; may indicate a W-vs-kW unit bug or a performance-curve blow-up",
            ]
        );
        for warning in &warnings {
            assert_eq!(warning.source.as_ref(), "Multi Warning");
            assert_eq!(warning.step_index, None);
        }
    }

    #[test]
    fn core_contract_warning_emits_before_a_later_range_error() {
        let caps = CoreCapabilities::ELECTRIC
            | CoreCapabilities::THERMAL
            | CoreCapabilities::HAS_SETPOINT
            | CoreCapabilities::HAS_COP;
        let desc = core_validation_descriptor("Warning Then Error", caps);
        let mut out = core_output_with_capabilities(caps);
        out.performance.cop = Some(25.0);
        out.performance.main_power_w = Some(-1.0);
        let mut warnings = Vec::new();
        let err = super::validate_core_contract(&desc, &out, &mut warnings)
            .expect_err("negative main power still rejects after an earlier warning");
        assert_eq!(
            equipment_error_message(err),
            format!(
                "{}performance.main_power_w=-1 must be >= 0.0; negative main power is \
                 physically impossible",
                core_contract_error_prefix(&desc)
            )
        );
        assert_eq!(warnings.len(), 1, "the earlier cop warning is not lost");
        assert_eq!(
            warnings[0].message,
            "performance.cop=25 exceeds the plausible bound of 20.0 for residential \
             vapor-compression equipment; may indicate an inverted EIR curve or a \
             percent-as-ratio bug"
        );
    }

    fn electrical_expected(
        name: &str,
        detail: &str,
        load_w: f64,
        generation_w: f64,
        reactive_var: f64,
    ) -> String {
        format!(
            "port/core electrical consistency violation for '{name}': {detail} \
             (port deltas this step: load {load_w} W, generation {generation_w} W, \
             reactive {reactive_var} VAR)"
        )
    }

    #[test]
    fn port_core_electrical_consistency_reports_exact_cold_messages() {
        let desc = consistency_test_descriptor("Electrical Exact");

        let co = CoreOutput::default();
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(300.0, 0.0, 0.0),
        )
        .expect_err("undeclared port contribution must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is None but the electrical port received an active-power \
                 contribution",
                300.0,
                0.0,
                0.0,
            )
        );

        let co = electric_core_output(ElectricPower::Consumption(10.0), None);
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(5.0, 0.0, 0.0),
        )
        .expect_err("consumption load mismatch must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is Consumption(10 W) but the port load delta is 5 W \
                 (expected 10 W)",
                5.0,
                0.0,
                0.0,
            )
        );

        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(10.0, 2.0, 0.0),
        )
        .expect_err("consumption with generation contribution must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is Consumption(10 W) but the port received a generation \
                 contribution of 2 W (expected 0 W)",
                10.0,
                2.0,
                0.0,
            )
        );

        let co = electric_core_output(ElectricPower::Generation(20.0), None);
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(0.0, -15.0, 0.0),
        )
        .expect_err("generation mismatch must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is Generation(20 W) but the port generation delta is -15 W \
                 (expected -20 W)",
                0.0,
                -15.0,
                0.0,
            )
        );

        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(3.0, -20.0, 0.0),
        )
        .expect_err("generation with load contribution must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is Generation(20 W) but the port received a load contribution \
                 of 3 W (expected 0 W)",
                3.0,
                -20.0,
                0.0,
            )
        );

        let co = electric_core_output(ElectricPower::Bidirectional(5.0), None);
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(3.0, 1.0, 0.0),
        )
        .expect_err("bidirectional net mismatch must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.electric_w is Bidirectional(5 W) but the net port active delta is 4 W \
                 (expected 5 W)",
                3.0,
                1.0,
                0.0,
            )
        );

        let co = electric_core_output(ElectricPower::Consumption(10.0), Some(2.5));
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(10.0, 0.0, 1.5),
        )
        .expect_err("reactive value mismatch must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.reactive_power_var is Some(2.5) but the port reactive delta is 1.5 VAR \
                 (expected 2.5 VAR)",
                10.0,
                0.0,
                1.5,
            )
        );

        let co = electric_core_output(ElectricPower::Consumption(10.0), None);
        let err = validate_port_core_electrical_consistency(
            &desc,
            &co,
            accumulator(0.0, 0.0, 0.0),
            &accumulator(10.0, 0.0, 1.1),
        )
        .expect_err("reactive None with port reactive must fail");
        assert_eq!(
            equipment_error_message(err),
            electrical_expected(
                "Electrical Exact",
                "flows.reactive_power_var is None but the port reactive delta is 1.1 VAR \
                 (expected 0 VAR)",
                10.0,
                0.0,
                1.1,
            )
        );
    }

    fn thermal_descriptor(name: &str, end_use: EndUse) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(88),
            name: name.to_string(),
            end_use,
            equipment_type: Cow::Borrowed("Heat Pump"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    fn thermal_core_output(thermal_output_w: Option<f64>) -> CoreOutput {
        CoreOutput {
            flows: CoreFlows {
                thermal_output_w,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn thermal_slots(zones: usize) -> PortSlots {
        PortSlots {
            thermal: (0..zones)
                .map(|index| ThermalAccumulator::new(ZoneId(index as u16 + 1)))
                .collect(),
            ..Default::default()
        }
    }

    fn hvac_thermal_expected(
        name: &str,
        step_index: Option<u64>,
        port_total: f64,
        equip_total: f64,
        diff: f64,
    ) -> String {
        let step = step_index.map_or_else(String::new, |index| format!(" at step {index}"));
        format!(
            "HVAC thermal consistency{step} for '{name}': HVAC port total {port_total:.6} W \
             does not match equipment thermal_output_w {equip_total:.6} W (diff {diff:.6} W)"
        )
    }

    #[test]
    fn port_core_thermal_consistency_reports_exact_cold_message() {
        let desc = thermal_descriptor("Thermal Exact", EndUse::HVAC_HEATING);
        let pre = thermal_slots(2);
        let mut post = pre.clone();
        post.thermal[0].add(1000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[1].add(500.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let co = thermal_core_output(Some(1000.0));

        let err = validate_port_core_thermal_consistency(&desc, &co, &pre, &post, Some(7))
            .expect_err("thermal total mismatch must fail");
        assert_eq!(
            invalid_state_error_message(err),
            "HVAC thermal consistency at step 7 for 'Thermal Exact': HVAC port total \
             1500.000000 W does not match equipment thermal_output_w 1000.000000 W \
             (diff 500.000000 W)"
        );

        let err = validate_port_core_thermal_consistency(&desc, &co, &pre, &post, None)
            .expect_err("thermal total mismatch must fail");
        assert_eq!(
            invalid_state_error_message(err),
            "HVAC thermal consistency for 'Thermal Exact': HVAC port total 1500.000000 W \
             does not match equipment thermal_output_w 1000.000000 W (diff 500.000000 W)"
        );
    }

    #[test]
    fn port_core_thermal_consistency_scoped_matches_full_table() {
        let desc = thermal_descriptor("Thermal Parity", EndUse::HVAC_HEATING);
        let pre = thermal_slots(3);
        let mut post = pre.clone();
        post.thermal[0].add(400.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[1].add(-150.0, 0.0, 0.0, ThermalCategory::HvacCooling);
        post.thermal[2].add(50.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let all_indices = [0, 1, 2];

        let ok_co = thermal_core_output(Some(300.0));
        validate_port_core_thermal_consistency(&desc, &ok_co, &pre, &post, None)
            .expect("matching full-table total must pass");
        validate_port_core_thermal_consistency_for_indices(
            &desc,
            &ok_co,
            &pre,
            &post,
            &all_indices,
            None,
        )
        .expect("matching scoped total must pass");

        let bad_co = thermal_core_output(Some(999.0));
        let full_err = validate_port_core_thermal_consistency(&desc, &bad_co, &pre, &post, Some(3))
            .expect_err("mismatched full-table total must fail");
        let scoped_err = validate_port_core_thermal_consistency_for_indices(
            &desc,
            &bad_co,
            &pre,
            &post,
            &all_indices,
            Some(3),
        )
        .expect_err("mismatched scoped total must fail");
        let full_message = invalid_state_error_message(full_err);
        let scoped_message = invalid_state_error_message(scoped_err);
        assert_eq!(scoped_message, full_message);
        assert_eq!(
            full_message,
            hvac_thermal_expected("Thermal Parity", Some(3), 300.0, 999.0, 699.0)
        );
    }

    #[test]
    fn port_core_thermal_consistency_scoped_ignores_unselected_slots() {
        let desc = thermal_descriptor("Thermal Scoped", EndUse::HVAC_HEATING);
        let pre = thermal_slots(2);
        let mut post = pre.clone();
        post.thermal[0].add(1000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[1].add(5000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let co = thermal_core_output(Some(1000.0));

        validate_port_core_thermal_consistency_for_indices(&desc, &co, &pre, &post, &[0], None)
            .expect("the selected slot matches its reported thermal output");
        let err = validate_port_core_thermal_consistency(&desc, &co, &pre, &post, None)
            .expect_err("the full table still sees the unselected zone");
        assert_eq!(
            invalid_state_error_message(err),
            hvac_thermal_expected("Thermal Scoped", None, 6000.0, 1000.0, 5000.0)
        );
    }

    #[test]
    fn port_core_thermal_consistency_scoped_and_full_share_tolerance_boundary() {
        let desc = thermal_descriptor("Thermal Tolerance", EndUse::HVAC_HEATING);
        let pre = thermal_slots(1);
        let mut post = pre.clone();
        post.thermal[0].add(1000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let indices = [0];

        let boundary_co = thermal_core_output(Some(1001.0));
        validate_port_core_thermal_consistency(&desc, &boundary_co, &pre, &post, None)
            .expect("diff equal to tolerance passes on the full table");
        validate_port_core_thermal_consistency_for_indices(
            &desc,
            &boundary_co,
            &pre,
            &post,
            &indices,
            None,
        )
        .expect("diff equal to tolerance passes on the scoped path");

        let over_co = thermal_core_output(Some(1001.5));
        let full_err = validate_port_core_thermal_consistency(&desc, &over_co, &pre, &post, None)
            .expect_err("diff past tolerance fails on the full table");
        let scoped_err = validate_port_core_thermal_consistency_for_indices(
            &desc, &over_co, &pre, &post, &indices, None,
        )
        .expect_err("diff past tolerance fails on the scoped path");
        assert_eq!(
            invalid_state_error_message(scoped_err),
            invalid_state_error_message(full_err)
        );
    }

    #[test]
    fn port_core_thermal_consistency_scoped_preserves_table_order_association() {
        let desc = thermal_descriptor("Thermal Order", EndUse::HVAC_HEATING);
        let pre = thermal_slots(4);
        let mut post = pre.clone();
        // In live table order the running sum is ((1e16 + 1.0) - 1e16) + 1.0 = 1.0.
        post.thermal[0].add(1.0e16, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[1].add(1.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[2].add(-1.0e16, 0.0, 0.0, ThermalCategory::HvacHeating);
        post.thermal[3].add(1.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let co = thermal_core_output(Some(3.0));
        let all_indices = [0, 1, 2, 3];

        let full_err = validate_port_core_thermal_consistency(&desc, &co, &pre, &post, None)
            .expect_err("order-sensitive total must mismatch");
        let scoped_err = validate_port_core_thermal_consistency_for_indices(
            &desc,
            &co,
            &pre,
            &post,
            &all_indices,
            None,
        )
        .expect_err("scoped order-sensitive total must mismatch");
        let full_message = invalid_state_error_message(full_err);
        assert_eq!(invalid_state_error_message(scoped_err), full_message);
        assert_eq!(
            full_message,
            hvac_thermal_expected("Thermal Order", None, 1.0, 3.0, 2.0)
        );
    }

    #[test]
    fn port_core_thermal_consistency_non_hvac_passes_both_entry_points() {
        let desc = thermal_descriptor("Water Heater", EndUse::WATER_HEATING);
        let pre = thermal_slots(1);
        let mut post = pre.clone();
        post.thermal[0].add(5000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        let co = thermal_core_output(Some(0.0));
        validate_port_core_thermal_consistency(&desc, &co, &pre, &post, None)
            .expect("non-HVAC equipment is not subject to the HVAC thermal check");
        validate_port_core_thermal_consistency_for_indices(&desc, &co, &pre, &post, &[0], None)
            .expect("non-HVAC scoped check also passes");
    }
}
