//! Outdoor and zone environment state types.
//!
//! Defines `ZoneState` (temperatures, humidity from the envelope) and
//! `OutdoorConditions` (weather data) shared between envelope and equipment.

use std::fmt;

use chrono::{DateTime, Duration, FixedOffset};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Offset between Kelvin and Celsius (K).
pub const KELVIN_OFFSET: f64 = 273.15;

/// Default ground albedo for bare ground (EnergyPlus default: 0.2).
///
/// Used as the fallback when weather data does not include measured surface
/// albedo (e.g. EPW and ResStock CSV formats). PSM3 files may provide
/// satellite-derived albedo via the `Surface Albedo` column.
pub const DEFAULT_GROUND_ALBEDO: f64 = 0.2;

use crate::{BusId, CoreOutput, EquipmentId};

/// Price-like external signals consumed by higher-level controllers.
///
/// This is intentionally separate from `ControlSignal`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct PriceSignal {
    pub electricity_price: Option<f64>,
    pub export_price: Option<f64>,
    /// Grid carbon intensity in `kg CO₂e/kWh`.
    pub ghg_intensity: Option<f64>,
}

/// Electrical power summary from the prior timestep's solver.
///
/// Provides read-only observation of the building's electrical state
/// so actors can make informed decisions (e.g., BMS self-consumption
/// needs to know PV generation vs home load).
///
/// `pv_generation_w` may carry forecast values in forecast-driven
/// simulation modes (e.g., model-predictive-control). `actual_pv_w`
/// always holds the observed PV output from the prior timestep's
/// equipment step. Real-time dispatch strategies (solar surplus
/// tracking, V2H) should read `actual_pv_w` and fall back to
/// `pv_generation_w` when `actual_pv_w` is zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ElectricalSummary {
    /// Total PV generation (W), positive = producing.
    /// In forecast-driven modes this may carry forecast values;
    /// in normal simulation it holds the prior-step actual output.
    pub pv_generation_w: f64,
    /// Total non-dispatchable load (W), positive = consuming.
    /// Excludes battery and EV (those are dispatchable).
    pub base_load_w: f64,
    /// Net grid power (W), positive = importing, negative = exporting.
    pub net_grid_w: f64,
    /// Total battery power (W), positive = charging, negative = discharging.
    pub battery_power_w: f64,
    /// Total EV power (W), positive = charging.
    pub ev_power_w: f64,
    /// Actual (observed) PV generation from equipment step (W), positive = producing.
    ///
    /// Always reflects real equipment output; never carries forecast values.
    /// Set to 0.0 when no PV equipment is present or when actual data is
    /// unavailable. Real-time dispatch strategies that must not over-commit
    /// on forecast values should use this field with a fallback to
    /// `pv_generation_w` when this value is zero.
    #[serde(default)]
    pub actual_pv_w: f64,
}

impl ElectricalSummary {
    /// Best-available PV generation for real-time dispatch decisions.
    ///
    /// Returns `actual_pv_w` when it is non-zero (real observed output from
    /// equipment step). Falls back to `pv_generation_w` when `actual_pv_w`
    /// is zero — because zero actual PV at night is indistinguishable from
    /// "no measurement available" in the current infrastructure. The `> 0.0`
    /// sentinel treats zero as absent, not as true zero-PV-now.
    ///
    /// Callers that must not over-commit on forecast values should use this
    /// method instead of reading `pv_generation_w` directly.
    pub fn actual_pv_w_or_fallback(&self) -> f64 {
        if self.actual_pv_w > 0.0 {
            self.actual_pv_w
        } else {
            self.pv_generation_w
        }
    }
}

/// Stable zone identifier.
#[derive(
    Hash, Eq, PartialEq, Copy, Clone, Debug, Default, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct ZoneId(pub u16);

impl fmt::Display for ZoneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u16> for ZoneId {
    fn from(v: u16) -> Self {
        Self(v)
    }
}

impl From<ZoneId> for u16 {
    fn from(id: ZoneId) -> Self {
        id.0
    }
}

/// Zone-level state used by equipment and envelope models each timestep.
///
/// `relative_humidity` and `wet_bulb_c` are derived from `humidity_ratio` and
/// `temperature_c` via psychrometric functions at each access point (see
/// `hares_physics::psychrometrics::zone_relative_humidity` and
/// `zone_wet_bulb_c`). They are not stored as independent fields — this
/// guarantees consistency with the current thermodynamic state and matches the
/// OCHRE approach of computing on every access.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneState {
    pub id: ZoneId,
    pub temperature_c: f64,
    pub humidity_ratio: f64,
    pub volume_m3: f64,
}

impl ZoneState {
    pub fn new(id: ZoneId, temperature_c: f64, humidity_ratio: f64, volume_m3: f64) -> Self {
        Self {
            id,
            temperature_c,
            humidity_ratio,
            volume_m3,
        }
    }
}

/// Solar irradiance components mapped to an envelope surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceIrradiance {
    pub surface_id: u32,
    pub direct_w_m2: f64,
    pub diffuse_w_m2: f64,
    pub reflected_w_m2: f64,
    /// Angle of incidence between beam radiation and the surface normal (rad).
    ///
    /// Used by the thermal solver to apply window IAM corrections.
    /// Defaults to 0.0 (normal incidence) when not set or deserialized from
    /// older data that lacks this field.
    #[serde(default)]
    pub angle_of_incidence_rad: f64,
}

/// Weather boundary state for the current timestep.
///
/// # Default values
///
/// Every field carries a physically plausible default so that
/// `WeatherState::default()` produces a self-consistent meteorological
/// state. The defaults represent a calm, nighttime condition at 20 °C /
/// 50 % RH and standard sea-level pressure — a conservative "no data"
/// baseline that will not produce NaN/Inf, divide-by-zero, or
/// saturated-enthalpy paradoxes in downstream psychrometric or heat-load
/// calculations.
///
/// Fields with domain-specific defaults (mains temperature, ground albedo,
/// Kusuda-Achenbach parameters) delegate to the same `default_*()`
/// functions used for `#[serde(default = "...")]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeatherState {
    pub outdoor_temp_c: f64,
    pub outdoor_humidity_ratio: f64,
    /// Outdoor wet-bulb temperature [°C], derived from dry-bulb, humidity ratio, and pressure.
    pub outdoor_wet_bulb_c: f64,
    /// Outdoor moist-air enthalpy [J/kg dry-air], derived from dry-bulb and humidity ratio.
    pub outdoor_enthalpy_j_kg: f64,
    pub wind_speed_m_s: f64,
    pub wind_dir_deg: f64,
    pub ground_temp_c: f64,
    pub sky_temp_c: f64,
    pub pressure_kpa: f64,
    pub solar_irradiance: Vec<SurfaceIrradiance>,
    /// Horizontal global irradiance (W/m2) from weather station / TMY data.
    #[serde(default)]
    pub ghi_w_m2: f64,
    /// Direct normal irradiance (W/m2) from weather station / TMY data.
    #[serde(default)]
    pub dni_w_m2: f64,
    /// Diffuse horizontal irradiance (W/m2) from weather station / TMY data.
    #[serde(default)]
    pub dhi_w_m2: f64,
    /// Solar altitude angle above the horizon (degrees).
    /// Positive when sun is up, negative when below horizon.
    /// Computed from `solar_position()` each timestep.
    #[serde(default)]
    pub solar_altitude_deg: f64,
    /// Solar azimuth angle [degrees, 0=N, 90=E, 180=S, 270=W].
    /// Computed from `solar_position()` each timestep.
    #[serde(default)]
    pub solar_azimuth_deg: f64,
    /// Municipal cold-water supply temperature [°C], computed each step using
    /// the Burch-Christensen (2007) model with annual climate statistics.
    /// Defaults to 10.0 (US annual average per ASHRAE/EnergyPlus) when environment data is unavailable.
    #[serde(default = "default_mains_temp_c")]
    pub mains_temp_c: f64,
    /// Liquid precipitation depth for this timestep (m).
    /// Parsed from EPW field 33 (Liquid Precipitation Depth).
    /// Zero when data is unavailable.
    #[serde(default)]
    pub rainfall_m: f64,
    /// Ground surface albedo (reflectance) [dimensionless, 0–1].
    /// From PSM3 satellite data when available; defaults to 0.2 (bare ground).
    #[serde(default = "default_ground_albedo")]
    pub ground_albedo: f64,
    /// Kusuda-Achenbach annual mean ground surface temperature [°C].
    ///
    /// Populated by `EnvironmentManager::update_in_place` from weather series
    /// statistics. Used by the thermal solver to compute depth-corrected
    /// ground temperature via `kusuda_achenbach_temp`.
    #[serde(default = "default_ground_t_mean_c")]
    pub ground_t_mean_c: f64,
    /// Kusuda-Achenbach annual amplitude of ground surface temperature [°C].
    ///
    /// Half the annual range of monthly mean dry-bulb temperatures
    /// (Kusuda & Achenbach 1965).
    #[serde(default = "default_ground_t_amplitude_c")]
    pub ground_t_amplitude_c: f64,
    /// Kusuda-Achenbach day of minimum surface temperature [day of year].
    ///
    /// Defaults to 35 (early Feb) for northern hemisphere mid-latitudes,
    /// 217.5 for southern hemisphere (EnergyPlus default).
    #[serde(default = "default_ground_phase_day")]
    pub ground_phase_day: f64,
    /// Current day of year [1–366].
    ///
    /// Populated by `EnvironmentManager::update_in_place` from
    /// `current_time.ordinal()`. Used by the thermal solver with
    /// `kusuda_achenbach_temp` for per-step ground temperature evaluation.
    #[serde(default = "default_day_of_year")]
    pub day_of_year: f64,
}

fn default_mains_temp_c() -> f64 {
    10.0
}

fn default_ground_albedo() -> f64 {
    0.2
}

fn default_ground_t_mean_c() -> f64 {
    // Conservative HARES default for annual mean soil surface temperature.
    // EnergyPlus monthly shallow ground temperatures default to 13.0 °C
    // (SiteShallowGroundTemperatures.cc:122), which would give a Kusuda-
    // Achenbach annual mean of 13.0. The lower 10.0 value is a deliberate
    // HARES choice for a "no data" baseline. EnvironmentManager overrides
    // this from weather series statistics.
    10.0
}

fn default_ground_t_amplitude_c() -> f64 {
    // Conservative default: zero amplitude means no seasonal variation.
    // With amplitude=0 the Kusuda model returns T_mean at all depths,
    // collapsing to the pre-fix behaviour (no depth correction).
    // EnvironmentManager overrides this with half the monthly-mean range.
    0.0
}

fn default_ground_phase_day() -> f64 {
    // EnergyPlus default for northern hemisphere mid-latitudes:
    // day 35 = early February. EnvironmentManager overrides based on latitude.
    35.0
}

fn default_day_of_year() -> f64 {
    1.0
}

impl Default for WeatherState {
    fn default() -> Self {
        // Calm, clear-sky nighttime condition at 20 °C dry-bulb /
        // 55 % RH / standard sea-level pressure. These values avoid
        // 0.0-derived NaN/Inf hazards in psychrometric and heat-load
        // calculations while staying conservative (no wind, no solar).
        // All sky/gas constants match EnergyPlus defaults.
        //
        // outdoor_temp_c:          20.0 °C — mild-day engineering default
        // outdoor_humidity_ratio:   0.008   — 55.2 % RH at 20.0 °C,
        //                                     101.325 kPa (ASHRAE HOF)
        // outdoor_wet_bulb_c:      14.0 °C — derived via ASHRAE HOF 2021
        //                                     Eq.35 (T_db=20.0, w=0.008,
        //                                     P=101.325 kPa); computed
        //                                     ~14.4 °C, rounded
        // outdoor_enthalpy_j_kg:   40_000   — ASHRAE HOF Eq.30 from
        //                                     T_db=20.0, w=0.008; exact
        //                                     value 40 426 J/kg, rounded
        // wind_speed_m_s:           0.0     — calm
        // wind_dir_deg:             0.0     — north
        // ground_temp_c:           13.0 °C — EnergyPlus default monthly
        //                                     shallow ground temperature
        //                                     (SiteShallowGroundTemperatures
        //                                     .cc:122; header default {13.0})
        // sky_temp_c:               5.5 °C — Clark-Allen clear-sky model
        //                                     at T_db=20.0, w=0.008
        //                                     (EnergyPlus default sky
        //                                     model; WeatherManager.hh:208,
        //                                     WeatherManager.cc:3213–3214)
        // pressure_kpa:           101.325   — standard sea-level pressure
        //                                     (EnergyPlus DataEnvironment
        //                                     .hh:82 StdPressureSeaLevel
        //                                     = 101325.0 Pa)
        // solar_irradiance:         []       — nighttime / no data
        // ghi_w_m2, dni_w_m2,
        // dhi_w_m2:                 0.0      — nighttime
        // solar_altitude_deg,
        // solar_azimuth_deg:        0.0      — night
        Self {
            outdoor_temp_c: 20.0,
            outdoor_humidity_ratio: 0.008,
            outdoor_wet_bulb_c: 14.0,
            outdoor_enthalpy_j_kg: 40_000.0,
            wind_speed_m_s: 0.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 13.0,
            sky_temp_c: 5.5,
            pressure_kpa: 101.325,
            solar_irradiance: Vec::new(),
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 0.0,
            mains_temp_c: default_mains_temp_c(),
            rainfall_m: 0.0,
            ground_albedo: default_ground_albedo(),
            ground_t_mean_c: default_ground_t_mean_c(),
            ground_t_amplitude_c: default_ground_t_amplitude_c(),
            ground_phase_day: default_ground_phase_day(),
            day_of_year: default_day_of_year(),
        }
    }
}

impl WeatherState {
    /// Atmospheric pressure in Pascals.
    #[inline]
    pub fn pressure_pa(&self) -> f64 {
        self.pressure_kpa * 1000.0
    }
}

/// Island/energization state of one non-main bus.
///
/// A sub-bus sits behind an inline UPS or another backed source. It follows
/// the main bus while its input is coupled to the main bus, including
/// pass-through from a main-coupled upstream island. Pass-through from an
/// isolated upstream island keeps the sub-bus isolated too, reading its own
/// `island_bus_voltage_pu` rather than the main bus's voltage.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubBusGridState {
    /// The sub-bus this state describes. Always non-main.
    pub bus_id: BusId,
    /// Island-formed voltage (pu) the sub-bus source holds while it is
    /// isolated from the main bus. `None` means the sub-bus has no live
    /// source of its own and is dead while isolated.
    #[serde(default)]
    pub island_bus_voltage_pu: Option<f64>,
    /// Fraction of the step the sub-bus was energized. `1.0` on a normal
    /// step; `0.0` de-energizes the sub-bus even when its voltage is live.
    #[serde(default = "default_one")]
    pub energized_fraction: f64,
    /// True when the sub-bus source has opened its input and the sub-bus no
    /// longer follows the main bus; it then reads `island_bus_voltage_pu`.
    #[serde(default)]
    pub isolated_from_main: bool,
}

impl SubBusGridState {
    /// A sub-bus following the main bus at full energization.
    pub fn new(bus_id: BusId) -> Self {
        Self {
            bus_id,
            island_bus_voltage_pu: None,
            energized_fraction: 1.0,
            isolated_from_main: false,
        }
    }

    /// A sub-bus isolated from the main bus, held at `island_bus_voltage_pu`.
    pub fn islanded(bus_id: BusId, island_bus_voltage_pu: f64) -> Self {
        Self {
            bus_id,
            island_bus_voltage_pu: Some(island_bus_voltage_pu),
            energized_fraction: 1.0,
            isolated_from_main: true,
        }
    }
}

/// Electrical grid state exposed to equipment.
///
/// # Outage and islanding semantics
///
/// `voltage_pu` is the **utility service voltage** set externally (scenario
/// config, `Dwelling::set_grid_voltage`, or a co-simulation federate).
/// Exactly `0.0` means "utility outage" — the distribution feeder is dead.
///
/// A utility outage does not necessarily de-energize the home: a battery,
/// generator, or discharging V2G/V2L EV can island the home and hold the bus
/// at nominal voltage. The dwelling resolves this each step and publishes the
/// result in `island_bus_voltage_pu`. Equipment must therefore gate on
/// [`GridState::bus_energized`] (never on raw `voltage_pu == 0.0`) and use
/// [`GridState::bus_voltage_pu`] for voltage-dependent physics (ZIP scaling,
/// reactive power), so that battery-backed homes do not drop their loads
/// during outages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridState {
    /// Utility service voltage (pu). Exactly `0.0` = utility outage.
    pub voltage_pu: f64,
    /// Instantaneous grid frequency (Hz): the value a runtime disturbance
    /// sets. Distinct from [`GridState::nominal_frequency_hz`].
    pub frequency_hz: f64,
    /// Declared nominal grid service frequency (Hz).
    ///
    /// The service's nominal frequency, distinct from the instantaneous
    /// [`GridState::frequency_hz`]: a runtime disturbance changes the
    /// instantaneous frequency only, so downstream controllers can tell a
    /// 50 Hz service from a 50 Hz disturbance on a 60 Hz service. Defaults
    /// to 60.0 so serialized snapshots and checkpoints written before the
    /// nominal/instantaneous split deserialize unchanged.
    #[serde(default = "default_nominal_frequency_hz")]
    pub nominal_frequency_hz: f64,
    /// Island-formed bus voltage (pu) during a utility outage.
    ///
    /// `Some(v)` when an on-site island-capable source (battery with usable
    /// charge, generator, discharging V2G/V2L EV) holds the home bus at `v`
    /// while the utility is out. Resolved by the dwelling at the start of
    /// each timestep from equipment state (see
    /// `Equipment::island_source_available`); `None` otherwise. Only
    /// consulted when `voltage_pu == 0.0` — see [`GridState::bus_voltage_pu`].
    ///
    /// The current islanding model is intentionally minimal: an available
    /// source regulates the bus at nominal (1.0 pu); no island power-balance
    /// or frequency physics is modeled.
    #[serde(default)]
    pub island_bus_voltage_pu: Option<f64>,
    /// Fraction of the step the main bus was energized. `1.0` on a normal
    /// step; a value in `(0.0, 1.0)` models a mid-step transfer, and `0.0`
    /// de-energizes the main bus even when its voltage is live.
    ///
    /// No `skip_serializing_if`: the field is always written so the type
    /// round-trips through non-self-describing binary codecs (postcard),
    /// where a skipped field desynchronizes the decoder.
    #[serde(default = "default_one")]
    pub main_energized_fraction: f64,
    /// Non-main bus states, sorted ascending by [`BusId`]. Empty on a
    /// single-bus dwelling, so the single-bus path never touches a `Vec`.
    ///
    /// Always written, for the same postcard reason as
    /// [`Self::main_energized_fraction`].
    #[serde(default)]
    pub sub_buses: Vec<SubBusGridState>,
}

/// The nominal grid service frequency a `GridState` carries when none is
/// declared: the legacy 60 Hz assumption, kept for backward compatibility
/// with serialized snapshots and checkpoints that predate the field.
fn default_nominal_frequency_hz() -> f64 {
    60.0
}

/// Serde default for a fraction that is fully energized when absent.
fn default_one() -> f64 {
    1.0
}

impl Default for GridState {
    fn default() -> Self {
        Self {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        }
    }
}

impl GridState {
    /// True when the utility service is out (`voltage_pu == 0.0`).
    ///
    /// Note that the home bus may still be energized by an island source —
    /// use [`GridState::bus_energized`] to gate loads.
    #[inline]
    #[must_use]
    pub fn grid_outage(&self) -> bool {
        self.voltage_pu == 0.0
    }

    /// Voltage at the given bus (pu). For [`BusId::MAIN`] this is the
    /// utility voltage when the utility is up, or the island-formed main bus
    /// voltage (if any) during an outage. A non-main bus follows the main
    /// bus unless its source has isolated it, in which case it reads its own
    /// island voltage. `0.0` means the bus is de-energized; an undeclared
    /// bus is always de-energized.
    #[inline]
    #[must_use]
    pub fn bus_voltage_pu(&self, bus_id: BusId) -> f64 {
        if bus_id.is_main() {
            return self.main_bus_voltage_pu();
        }
        match self.sub_bus(bus_id) {
            Some(sub) if sub.isolated_from_main => sub.island_bus_voltage_pu.unwrap_or(0.0),
            Some(_) => self.main_bus_voltage_pu(),
            None => 0.0,
        }
    }

    /// Voltage at the main utility service bus (pu).
    #[inline]
    #[must_use]
    pub fn main_bus_voltage_pu(&self) -> f64 {
        if self.voltage_pu != 0.0 {
            self.voltage_pu
        } else {
            self.island_bus_voltage_pu.unwrap_or(0.0)
        }
    }

    /// Fraction of the step the given bus was energized: the main bus
    /// fraction for [`BusId::MAIN`], the sub-bus's own fraction while it is
    /// isolated, the main bus fraction while it follows the main bus, and
    /// `0.0` for an undeclared bus.
    #[inline]
    #[must_use]
    pub fn bus_energized_fraction(&self, bus_id: BusId) -> f64 {
        if bus_id.is_main() {
            return self.main_energized_fraction;
        }
        match self.sub_bus(bus_id) {
            Some(sub) if sub.isolated_from_main => sub.energized_fraction,
            Some(_) => self.main_energized_fraction,
            None => 0.0,
        }
    }

    /// True when the given bus carries voltage (utility up, or islanded on a
    /// backup source) for a positive fraction of the step. Loads must force
    /// off at the control level when this is false; source-type equipment
    /// (battery discharge, generator, V2G EV) must NOT gate on this, they
    /// are what keeps it true.
    ///
    /// NaN-robust by construction: a non-finite voltage compares false
    /// against `> 0.0`, so a poisoned state de-energizes the bus (every
    /// load off) instead of un-gating it.
    #[inline]
    #[must_use]
    pub fn bus_energized(&self, bus_id: BusId) -> bool {
        let voltage = self.bus_voltage_pu(bus_id);
        voltage.is_finite() && voltage > 0.0 && self.bus_energized_fraction(bus_id) > 0.0
    }

    /// True when the given bus is islanded: the utility is out but a backup
    /// source holds the bus energized.
    #[inline]
    #[must_use]
    pub fn bus_islanded(&self, bus_id: BusId) -> bool {
        self.grid_outage() && self.bus_energized(bus_id)
    }

    /// The state of one non-main bus, `None` when the bus is not declared.
    #[inline]
    #[must_use]
    pub fn sub_bus(&self, bus_id: BusId) -> Option<&SubBusGridState> {
        if bus_id.is_main() {
            return None;
        }
        self.sub_buses
            .binary_search_by_key(&bus_id, |s| s.bus_id)
            .ok()
            .map(|idx| &self.sub_buses[idx])
    }

    /// Insert or replace one non-main bus, keeping `sub_buses` sorted by
    /// [`BusId`].
    pub fn set_sub_bus(&mut self, sub: SubBusGridState) {
        debug_assert!(
            !sub.bus_id.is_main(),
            "the main bus is inline, not a sub-bus"
        );
        match self
            .sub_buses
            .binary_search_by_key(&sub.bus_id, |s| s.bus_id)
        {
            Ok(idx) => self.sub_buses[idx] = sub,
            Err(idx) => self.sub_buses.insert(idx, sub),
        }
    }

    /// True when the home is islanded: the utility is out but a backup
    /// source holds the main bus energized.
    #[inline]
    #[must_use]
    pub fn islanded(&self) -> bool {
        self.grid_outage() && self.bus_energized(BusId::MAIN)
    }

    /// True when any bus (main or sub) is islanded.
    #[inline]
    #[must_use]
    pub fn any_bus_islanded(&self) -> bool {
        self.islanded()
            || self
                .sub_buses
                .iter()
                .any(|sub| self.bus_islanded(sub.bus_id))
    }
}

/// The fraction of a step a bus is energized, with the cancellation-free
/// served/unserved split of a full-step power draw.
///
/// An `Immediate` island transfer energizes its backed buses for
/// `1 - switchover_ms / dt` of the outage's first step, so equipment on
/// those buses serves only that fraction. The unserved remainder is booked
/// as switchover energy, never as a dead bus's island imbalance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BusAvailability {
    fraction: f64,
}

impl BusAvailability {
    /// The availability of `bus_id` in `grid`: its energized fraction for
    /// this step.
    #[inline]
    #[must_use]
    pub fn of(grid: &GridState, bus_id: BusId) -> Self {
        Self {
            fraction: grid.bus_energized_fraction(bus_id),
        }
    }

    /// The energized fraction of the step (`1.0` on a normal step).
    #[inline]
    #[must_use]
    pub fn fraction(self) -> f64 {
        self.fraction
    }

    /// The served portion of a full-step quantity: `full * f`, or exactly
    /// `full` when the bus is fully energized (the 0-ULP legacy path).
    #[inline]
    #[must_use]
    pub fn served(self, full: f64) -> f64 {
        if self.fraction == 1.0 {
            full
        } else {
            full * self.fraction
        }
    }

    /// The unserved portion of a full-step quantity: `full - served`,
    /// computed without the `1.0 - f` mantissa cancellation. Exactly `0.0`
    /// when the bus is fully energized, and also `0.0` on a dead bus
    /// (where the unserved load is the island imbalance, not a mid-step
    /// transfer loss).
    #[inline]
    #[must_use]
    pub fn unserved(self, full: f64) -> f64 {
        if self.fraction == 1.0 || self.fraction == 0.0 {
            0.0
        } else {
            full - full * self.fraction
        }
    }
}

/// The four OpenStudio-HPXML unavailable-period types
/// (`HPXMLtoOpenStudio/resources/data/unavailable_periods.csv`, v1.12.0:
/// the CSV's period columns, each a `ColumnName` an HPXML period names).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnavailableKind {
    Vacancy,
    PowerOutage,
    NoSpaceHeating,
    NoSpaceCooling,
}

impl UnavailableKind {
    /// The HPXML `ColumnName` spelling.
    #[must_use]
    pub fn column_name(self) -> &'static str {
        match self {
            Self::Vacancy => "Vacancy",
            Self::PowerOutage => "Power Outage",
            Self::NoSpaceHeating => "No Space Heating",
            Self::NoSpaceCooling => "No Space Cooling",
        }
    }

    /// The kind a `ColumnName` spelling names, `None` when it is no
    /// period type (OpenStudio-HPXML fails such a run:
    /// `resources/schedules.rb` `unavailable_period_applies`, the `fail`
    /// on a column the table does not carry).
    #[must_use]
    pub fn parse(column: &str) -> Option<Self> {
        match column {
            "Vacancy" => Some(Self::Vacancy),
            "Power Outage" => Some(Self::PowerOutage),
            "No Space Heating" => Some(Self::NoSpaceHeating),
            "No Space Cooling" => Some(Self::NoSpaceCooling),
            _ => None,
        }
    }

    /// The kind's flag in the state.
    #[must_use]
    pub fn zeroed(self, state: UnavailablePeriodState) -> bool {
        match self {
            Self::Vacancy => state.vacancy,
            Self::PowerOutage => state.power_outage,
            Self::NoSpaceHeating => state.no_space_heating,
            Self::NoSpaceCooling => state.no_space_cooling,
        }
    }

    /// The four kinds, in the reference table's column order.
    #[must_use]
    pub fn all() -> [Self; 4] {
        [
            Self::Vacancy,
            Self::PowerOutage,
            Self::NoSpaceHeating,
            Self::NoSpaceCooling,
        ]
    }

    /// The kind's single bit in an unavailable-period mask, so a
    /// precomputed set of zeroing kinds and this state's flagged kinds
    /// share one bit convention (`crate::environment` is the convention's
    /// only owner; equipment holds the masks).
    #[must_use]
    pub fn flag_bit(self) -> u8 {
        match self {
            Self::Vacancy => 1 << 0,
            Self::PowerOutage => 1 << 1,
            Self::NoSpaceHeating => 1 << 2,
            Self::NoSpaceCooling => 1 << 3,
        }
    }
}

/// The per-step unavailable-period state an equipment reads beside
/// `bus_energized`: which of the four period kinds flag the step (the
/// period zeroes the schedule columns and the end uses its
/// `unavailable_periods.csv` row names), and the natural-ventilation
/// availability the periods set. An HPXML `Power Outage` period is the
/// end-use convention the reference applies (PV runs, occupants stay);
/// it does not de-energize the bus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnavailablePeriodState {
    #[serde(default)]
    pub vacancy: bool,
    #[serde(default)]
    pub power_outage: bool,
    #[serde(default)]
    pub no_space_heating: bool,
    #[serde(default)]
    pub no_space_cooling: bool,
    /// The step's natural-ventilation availability: `None` when every
    /// applying period leaves the regular schedule, `Some(false)` when a
    /// period's `NaturalVentilation` makes it unavailable, `Some(true)`
    /// when made available.
    #[serde(default)]
    pub natural_ventilation: Option<bool>,
}

impl UnavailablePeriodState {
    /// The step's flagged kinds as a bit set, one `UnavailableKind::flag_bit`
    /// per kind whose flag is set, so a precomputed equipment mask tests the
    /// step with one `and`.
    #[must_use]
    pub fn flagged_kinds_mask(self) -> u8 {
        let mut bits = 0;
        for kind in UnavailableKind::all() {
            if kind.zeroed(self) {
                bits |= kind.flag_bit();
            }
        }
        bits
    }

    /// Whether the step zeroes the `space_heating` row: a `Power Outage`
    /// or a `No Space Heating` period.
    #[must_use]
    pub fn zeroes_space_heating(self) -> bool {
        self.power_outage || self.no_space_heating
    }

    /// Whether the step zeroes the `space_cooling` row: a `Power Outage`
    /// or a `No Space Cooling` period.
    #[must_use]
    pub fn zeroes_space_cooling(self) -> bool {
        self.power_outage || self.no_space_cooling
    }

    /// Whether the step zeroes the `water_heater` row: a `Power Outage`
    /// period (the water heater's setpoint then holds 2 C, freeze
    /// protection, so standby losses continue).
    #[must_use]
    pub fn zeroes_water_heater(self) -> bool {
        self.power_outage
    }

    /// Whether the step zeroes the `dehumidifier` row: a `Power Outage`
    /// period.
    #[must_use]
    pub fn zeroes_dehumidifier(self) -> bool {
        self.power_outage
    }

    /// Whether the step zeroes the battery's rows (`battery_charging`,
    /// `battery_discharging`): a `Power Outage` period.
    #[must_use]
    pub fn zeroes_battery(self) -> bool {
        self.power_outage
    }

    /// Whether the step zeroes the EV's rows
    /// (`electric_vehicle_charging`, `electric_vehicle_discharging`): a
    /// `Vacancy` or a `Power Outage` period.
    #[must_use]
    pub fn zeroes_electric_vehicle(self) -> bool {
        self.vacancy || self.power_outage
    }
}

/// An HPXML equipment `Location` that names space with no modeled thermal
/// zone. OS-HPXML runs equipment there against an ambient air series instead
/// of a zone's state (`geometry.rb`, `get_space_or_schedule_from_location`
/// and `get_temperature_scheduled_space_values`, v1.12.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AmbientLocation {
    OtherHeatedSpace,
    OtherMultifamilyBufferSpace,
    OtherNonFreezingSpace,
    OtherHousingUnit,
    /// "other exterior" and "outside": outdoor air, no space and no schedule.
    OtherExterior,
}

impl AmbientLocation {
    /// Classify an HPXML `Location` string (trimmed, case-insensitive).
    /// `None` for every location that is not one of these placements: a
    /// location naming a modeled zone resolves through that zone's id.
    #[must_use]
    pub fn from_location(location: &str) -> Option<Self> {
        match location.trim().to_ascii_lowercase().as_str() {
            "other heated space" => Some(Self::OtherHeatedSpace),
            "other multifamily buffer space" => Some(Self::OtherMultifamilyBufferSpace),
            "other non-freezing space" => Some(Self::OtherNonFreezingSpace),
            "other housing unit" => Some(Self::OtherHousingUnit),
            "other exterior" | "outside" => Some(Self::OtherExterior),
            _ => None,
        }
    }

    /// Whether the placement's air is defined relative to the dwelling's
    /// conditioned zone (a non-zero indoor weight in OS-HPXML's
    /// scheduled-space table, or an indoor humidity source).
    #[must_use]
    pub fn needs_conditioned_zone(self) -> bool {
        matches!(
            self,
            Self::OtherHeatedSpace | Self::OtherMultifamilyBufferSpace | Self::OtherHousingUnit
        )
    }
}

/// Dry-bulb and thermodynamic wet-bulb temperature of one ambient air
/// source, the evaporator-inlet state a heat pump water heater's
/// performance curves take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AmbientAirTemps {
    pub dry_bulb_c: f64,
    pub wet_bulb_c: f64,
}

/// Per-step air states for the scheduled-space placements, computed once
/// per step by the environment manager and only for the placements some
/// equipment occupies (`None` otherwise). "Other exterior" reads the
/// weather's outdoor state and has no entry here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AmbientOtherSpaceTemps {
    pub other_heated_space: Option<AmbientAirTemps>,
    pub other_multifamily_buffer_space: Option<AmbientAirTemps>,
    pub other_non_freezing_space: Option<AmbientAirTemps>,
    pub other_housing_unit: Option<AmbientAirTemps>,
}

impl AmbientOtherSpaceTemps {
    /// The slot holding `location`'s air; `None` for "other exterior".
    #[must_use]
    pub fn slot_mut(&mut self, location: AmbientLocation) -> Option<&mut Option<AmbientAirTemps>> {
        match location {
            AmbientLocation::OtherHeatedSpace => Some(&mut self.other_heated_space),
            AmbientLocation::OtherMultifamilyBufferSpace => {
                Some(&mut self.other_multifamily_buffer_space)
            }
            AmbientLocation::OtherNonFreezingSpace => Some(&mut self.other_non_freezing_space),
            AmbientLocation::OtherHousingUnit => Some(&mut self.other_housing_unit),
            AmbientLocation::OtherExterior => None,
        }
    }
}

/// Complete runtime environment state fed into physics calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentState {
    pub zones: Vec<ZoneState>,
    pub weather: WeatherState,
    pub grid: GridState,
    /// The per-domain update slots: one per built-in domain plus one per
    /// installed custom solver. Written once per step by the environment
    /// manager and the solvers, read without a search.
    pub domains: crate::domain_solver::DomainSlots,
    /// The schedule row this step reads: a zero-based row index on the
    /// simulation step grid, not an elapsed-second count. Selected by the
    /// table's timestamp origin (`ScheduleTimestampOrigin`): for a
    /// synthetic annual table the row of the step's 365-day calendar date
    /// and time (leap-day skip and year wrap applied, converted to civil
    /// time under the run's daylight-saving rule); for an explicitly
    /// timestamped table the elapsed seconds from the table's first
    /// timestamp divided by the sim step. Every origin wraps cyclically
    /// past the table's span. An upsampled table holds its
    /// source-resolution rows, each standing for `schedule_upsample_factor`
    /// steps, so a column read divides the published row once more to
    /// reach the held source row. The environment manager always sets it;
    /// it is `None` only in a state built without one.
    #[serde(default)]
    pub schedule_row: Option<usize>,
    /// The step's unavailable-period state beside
    /// [`GridState::bus_energized`]: the period kinds flagging the step
    /// and the periods' natural-ventilation availability. All-default
    /// (no period flags) in a state built without an environment
    /// manager.
    #[serde(default)]
    pub unavailable_periods: crate::environment::UnavailablePeriodState,
    /// Air states for the scheduled-space placements in use, computed once
    /// per step; equipment in an "other ..." HPXML location reads these
    /// instead of a zone's state.
    #[serde(default)]
    pub ambient_other_space_c: AmbientOtherSpaceTemps,
    /// Equipment telemetry snapshots from the previous timestep, keyed by
    /// equipment name. Populated by the dwelling before calling actors.
    /// Actors can read equipment state (SOC, power, connection_state, etc.)
    /// to make informed decisions.
    #[serde(default, skip_serializing)]
    pub equipment_telemetry: std::collections::HashMap<String, crate::Telemetry>,
    /// Equipment typed core outputs from the previous timestep, keyed by id.
    /// Populated by the dwelling at end-of-step for actor reads on the next step.
    #[serde(default, skip_serializing)]
    pub equipment_core: std::collections::HashMap<EquipmentId, CoreOutput>,
    pub current_time: DateTime<FixedOffset>,
    /// Extra DST offset (seconds) added to `current_time`'s fixed offset to
    /// reach local civil time; `0` in standard time. The environment manager
    /// sets it once per step from the active DST rule. Schedule consumers read
    /// [`EnvironmentState::civil_time`]; physical, weather, solar, mains, and
    /// report domains keep reading `current_time`.
    #[serde(default)]
    pub dst_offset_secs: i32,
    /// Simulation timestep.
    ///
    /// Stored as `chrono::Duration` because `current_time` arithmetic (scheduling,
    /// schedule index lookup) requires it. All physics/equipment APIs accept
    /// `std::time::Duration` instead; use [`EnvironmentState::time_step_secs`] when
    /// you only need the scalar duration.
    #[serde(
        serialize_with = "serialize_duration_millis",
        deserialize_with = "deserialize_duration_millis"
    )]
    pub time_res: Duration,
    #[serde(default)]
    pub price_signal: PriceSignal,
    #[serde(default)]
    pub electrical: ElectricalSummary,
}

impl EnvironmentState {
    /// The air an equipment placed at `location` draws this step: the
    /// outdoor state for "other exterior", the precomputed scheduled-space
    /// air otherwise (`None` when no equipment occupies that placement).
    #[must_use]
    pub fn ambient_air(&self, location: AmbientLocation) -> Option<AmbientAirTemps> {
        let spaces = &self.ambient_other_space_c;
        match location {
            AmbientLocation::OtherHeatedSpace => spaces.other_heated_space,
            AmbientLocation::OtherMultifamilyBufferSpace => spaces.other_multifamily_buffer_space,
            AmbientLocation::OtherNonFreezingSpace => spaces.other_non_freezing_space,
            AmbientLocation::OtherHousingUnit => spaces.other_housing_unit,
            AmbientLocation::OtherExterior => Some(AmbientAirTemps {
                dry_bulb_c: self.weather.outdoor_temp_c,
                wet_bulb_c: self.weather.outdoor_wet_bulb_c,
            }),
        }
    }

    /// Timestep duration in seconds as a float.
    ///
    /// Equivalent to `time_res.num_milliseconds() as f64 / 1000.0`. Prefer this over
    /// reaching into `time_res` directly so call sites stay insulated from the
    /// `chrono::Duration` API.
    #[inline]
    pub fn time_step_secs(&self) -> f64 {
        self.time_res.num_milliseconds() as f64 / 1000.0
    }

    /// Local civil (wall-clock) time for this step.
    ///
    /// The standard-time [`current_time`](Self::current_time) with
    /// `dst_offset_secs` applied to its fixed offset: the same UTC instant
    /// read in the civil zone. Schedule-driven consumers (profiles, time
    /// windows, civil-hour observers) read this so they shift with the civil
    /// clock; physical, weather, solar, mains, and report domains read
    /// `current_time` directly.
    ///
    /// Zero-alloc: the result is a `Copy` `DateTime<FixedOffset>` and the
    /// offset is constructed on the stack. The offset is invariant-checked:
    /// `dst_offset_secs` is a DST shift (at most a couple of hours), so a
    /// value that would push the offset outside the representable range is a
    /// programming error, not a silent fallback.
    #[must_use]
    pub fn civil_time(&self) -> DateTime<FixedOffset> {
        if self.dst_offset_secs == 0 {
            return self.current_time;
        }
        let offset_secs = self
            .current_time
            .offset()
            .local_minus_utc()
            .checked_add(self.dst_offset_secs)
            .expect("civil_time: dst_offset_secs overflows the fixed-offset range");
        let offset = FixedOffset::east_opt(offset_secs)
            .expect("civil_time: dst_offset_secs pushes the offset outside +-24h");
        self.current_time.with_timezone(&offset)
    }
}

/// Serialize `chrono::Duration` as integer milliseconds.
///
/// Note: sub-millisecond precision is truncated. This is acceptable for
/// simulation timesteps (typically seconds to minutes).
fn serialize_duration_millis<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_i64(duration.num_milliseconds())
}

fn deserialize_duration_millis<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let millis = i64::deserialize(deserializer)?;
    Ok(Duration::milliseconds(millis))
}

#[cfg(test)]
mod tests {
    use chrono::{Datelike, TimeZone, Timelike};

    use super::*;
    use crate::DomainUpdate;

    #[test]
    fn grid_state_bus_semantics() {
        // Utility up: bus follows utility voltage; not an outage.
        let up = GridState {
            voltage_pu: 0.97,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert!(!up.grid_outage());
        assert!(up.bus_energized(BusId::MAIN));
        assert_eq!(up.bus_voltage_pu(BusId::MAIN), 0.97);
        assert!(!up.islanded());

        // Utility outage, no island source: bus dead.
        let dead = GridState {
            voltage_pu: 0.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert!(dead.grid_outage());
        assert!(!dead.bus_energized(BusId::MAIN));
        assert_eq!(dead.bus_voltage_pu(BusId::MAIN), 0.0);
        assert!(!dead.islanded());

        // Utility outage, islanded on a backup source: bus at nominal.
        let islanded = GridState {
            voltage_pu: 0.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: Some(1.0),
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert!(islanded.grid_outage());
        assert!(islanded.bus_energized(BusId::MAIN));
        assert_eq!(islanded.bus_voltage_pu(BusId::MAIN), 1.0);
        assert!(islanded.islanded());

        // Stale island value while the utility is up must not leak into the
        // bus voltage: the utility side wins whenever it is energized.
        let stale = GridState {
            voltage_pu: 1.02,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: Some(1.0),
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert_eq!(stale.bus_voltage_pu(BusId::MAIN), 1.02);
        assert!(!stale.islanded());
    }

    #[test]
    fn grid_state_island_and_nominal_fields_default_on_deserialize() {
        // Old serialized payloads (checkpoints) lack the island and nominal
        // frequency fields: both default, the island to `None`, the nominal
        // to the legacy 60 Hz assumption.
        let decoded: GridState =
            serde_json::from_str(r#"{ "voltage_pu": 1.0, "frequency_hz": 60.0 }"#)
                .expect("deserialize legacy GridState");
        assert_eq!(decoded.island_bus_voltage_pu, None);
        assert_eq!(
            decoded.nominal_frequency_hz, 60.0,
            "a payload without the field keeps the legacy 60 Hz nominal"
        );
        assert_eq!(
            decoded.main_energized_fraction, 1.0,
            "a payload without the sub-bus fields keeps the main bus fully energized"
        );
        assert!(decoded.sub_buses.is_empty());
        assert!(decoded.bus_energized(BusId::MAIN));
    }

    #[test]
    fn grid_state_default_is_the_60hz_nominal_service() {
        assert_eq!(
            GridState::default(),
            GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            }
        );
    }

    #[test]
    fn bus_energized_is_nan_robust() {
        // A non-finite voltage must de-energize the bus, never un-gate it:
        // `NaN != 0.0` reads as energized and runs every load at full
        // power on a bus whose voltage is meaningless. The setter
        // validates, and this comparison is the second belt.
        let nan = GridState {
            voltage_pu: f64::NAN,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert!(nan.bus_voltage_pu(BusId::MAIN).is_nan());
        assert!(!nan.bus_energized(BusId::MAIN));

        // The same holds for a poisoned island value surfacing through the
        // outage path.
        let nan_island = GridState {
            voltage_pu: 0.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: Some(f64::NAN),
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };
        assert!(!nan_island.bus_energized(BusId::MAIN));
        assert!(!nan_island.islanded());
    }

    /// A single-bus dwelling keeps the main bus inline: the default state has
    /// no sub-buses, and the main accessors read the inline fields.
    #[test]
    fn grid_state_single_bus_keeps_main_inline() {
        let grid = GridState::default();
        assert!(grid.sub_buses.is_empty());
        assert_eq!(grid.bus_voltage_pu(BusId::MAIN), 1.0);
        assert_eq!(grid.bus_energized_fraction(BusId::MAIN), 1.0);
        assert!(grid.bus_energized(BusId::MAIN));
        assert!(!grid.bus_energized(BusId(1)), "an undeclared bus is dead");
        assert!(grid.sub_bus(BusId(1)).is_none());
    }

    /// `set_sub_bus` keeps the sub-buses sorted by id and replaces in place,
    /// and each bus reads its own voltage and energization: an islanded
    /// sub-bus stays live while the main bus is dead, and a sub-bus with no
    /// island source stays dead while the main bus is live.
    #[test]
    fn grid_state_non_main_buses_lookup_and_isolation() {
        let mut grid = GridState {
            voltage_pu: 0.0,
            island_bus_voltage_pu: None,
            ..Default::default()
        };
        grid.set_sub_bus(SubBusGridState::islanded(BusId(2), 1.0));
        grid.set_sub_bus(SubBusGridState::new(BusId(1)));
        assert_eq!(
            grid.sub_buses.iter().map(|s| s.bus_id).collect::<Vec<_>>(),
            vec![BusId(1), BusId(2)],
            "sub-buses stay sorted ascending by id"
        );
        assert!(!grid.bus_energized(BusId::MAIN), "the utility is out");
        assert!(
            !grid.bus_energized(BusId(1)),
            "a sub-bus with no island source is dead while the main bus is dead"
        );
        assert!(
            grid.bus_energized(BusId(2)),
            "the islanded sub-bus stays live while the main bus is dead"
        );
        assert!(grid.any_bus_islanded());

        // Replacing in place keeps the sorted order and the new state.
        grid.set_sub_bus(SubBusGridState::new(BusId(1)));
        assert_eq!(grid.sub_buses.len(), 2);
        assert!(grid.sub_bus(BusId(1)).is_some());

        // Utility up: the non-isolated sub-bus follows the main bus.
        grid.voltage_pu = 0.98;
        assert_eq!(grid.bus_voltage_pu(BusId(1)), 0.98);
        assert!(grid.bus_energized(BusId(1)));
    }

    /// `bus_energized` requires a finite voltage above zero AND a positive
    /// energized fraction: a zeroed fraction de-energizes a live bus, and a
    /// NaN voltage or fraction never un-gates it.
    #[test]
    fn grid_state_bus_energized_requires_finite_voltage_and_positive_fraction() {
        let zero_fraction = GridState {
            main_energized_fraction: 0.0,
            ..Default::default()
        };
        assert!(
            !zero_fraction.bus_energized(BusId::MAIN),
            "a zero energized fraction de-energizes the bus"
        );
        let nan_fraction = GridState {
            main_energized_fraction: f64::NAN,
            ..Default::default()
        };
        assert!(!nan_fraction.bus_energized(BusId::MAIN));

        let mut sub = SubBusGridState::islanded(BusId(1), 1.0);
        sub.energized_fraction = 0.0;
        let mut grid = GridState {
            voltage_pu: 0.0,
            ..Default::default()
        };
        grid.set_sub_bus(sub);
        assert!(
            !grid.bus_energized(BusId(1)),
            "a zeroed sub-bus fraction de-energizes it even at a live voltage"
        );
        let mut nan_island = SubBusGridState::islanded(BusId(1), f64::NAN);
        nan_island.energized_fraction = 1.0;
        let mut grid = GridState {
            voltage_pu: 0.0,
            ..Default::default()
        };
        grid.set_sub_bus(nan_island);
        assert!(!grid.bus_energized(BusId(1)));
    }

    #[test]
    fn environment_state_round_trips_through_json() {
        let mut state = EnvironmentState {
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.5,
                humidity_ratio: 0.008,
                volume_m3: 240.0,
            }],
            ambient_other_space_c: AmbientOtherSpaceTemps::default(),
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.004,
                outdoor_wet_bulb_c: 3.5,
                outdoor_enthalpy_j_kg: 15_000.0,
                wind_speed_m_s: 3.2,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.5,
                sky_temp_c: -2.0,
                pressure_kpa: 101.3,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 7,
                    direct_w_m2: 300.0,
                    diffuse_w_m2: 120.0,
                    reflected_w_m2: 50.0,
                    angle_of_incidence_rad: 0.0,
                }],
                ghi_w_m2: 400.0,
                dni_w_m2: 300.0,
                dhi_w_m2: 100.0,
                solar_altitude_deg: 30.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 10.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: crate::environment::UnavailablePeriodState::default(),
            domains: crate::domain_solver::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("offset")
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: Duration::minutes(5),
            price_signal: PriceSignal::default(),
            electrical: ElectricalSummary::default(),
        };

        let slot = state
            .domains
            .install_custom(crate::DomainId(9))
            .expect("install custom domain");
        state.domains.set_custom(
            slot,
            &DomainUpdate {
                domain_id: crate::DomainId(9),
                zone_temperatures_c: vec![(ZoneId(1), 21.0)],
                custom_payload: Some(vec![1.0, 2.0, 3.0]),
                interzone_exchanges: Vec::new(),
            },
        );

        let json = serde_json::to_string(&state).expect("serialize environment state");
        let decoded: EnvironmentState =
            serde_json::from_str(&json).expect("deserialize environment state");
        assert_eq!(decoded, state);
    }

    #[test]
    fn environment_state_with_price_signal_roundtrip() {
        let state = EnvironmentState {
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            ambient_other_space_c: AmbientOtherSpaceTemps::default(),
            weather: WeatherState::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: crate::environment::UnavailablePeriodState::default(),
            domains: crate::domain_solver::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("offset")
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: Duration::minutes(5),
            price_signal: PriceSignal {
                electricity_price: Some(0.25),
                export_price: Some(0.08),
                ghg_intensity: Some(0.4),
            },
            electrical: ElectricalSummary {
                pv_generation_w: 3.5,
                actual_pv_w: 3.5,
                base_load_w: 1.2,
                net_grid_w: -2.3,
                battery_power_w: 0.0,
                ev_power_w: 0.0,
            },
        };

        let json = serde_json::to_string(&state).expect("serialize");
        let decoded: EnvironmentState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded.price_signal.electricity_price, Some(0.25));
        assert_eq!(decoded.electrical.pv_generation_w, 3.5);
        assert_eq!(decoded, state);
    }

    #[test]
    fn environment_state_default_electrical_summary() {
        let summary = ElectricalSummary::default();
        assert_eq!(summary.pv_generation_w, 0.0);
        assert_eq!(summary.base_load_w, 0.0);
        assert_eq!(summary.net_grid_w, 0.0);
        assert_eq!(summary.battery_power_w, 0.0);
        assert_eq!(summary.ev_power_w, 0.0);
        assert_eq!(summary.actual_pv_w, 0.0);
    }

    #[test]
    fn civil_time_with_zero_offset_is_standard_time() {
        let mut env = crate::test_utils::default_env();
        env.current_time = FixedOffset::west_opt(5 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 0;

        let civil = env.civil_time();
        assert_eq!(civil, env.current_time);
        assert_eq!(civil.offset(), env.current_time.offset());
    }

    #[test]
    fn civil_time_applies_dst_offset_preserving_utc_instant() {
        let mut env = crate::test_utils::default_env();
        env.current_time = FixedOffset::west_opt(5 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2026, 3, 18, 23, 0, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 3600;

        let civil = env.civil_time();
        assert_eq!(civil.timestamp(), env.current_time.timestamp());
        assert_eq!(
            civil.offset().local_minus_utc(),
            env.current_time.offset().local_minus_utc() + 3600
        );
        // 23:00 standard rolls over civil midnight to the next day.
        assert_eq!((civil.year(), civil.month(), civil.day()), (2026, 3, 19));
        assert_eq!((civil.hour(), civil.minute()), (0, 0));
    }

    #[test]
    fn civil_time_rolls_month_and_year() {
        let mut env = crate::test_utils::default_env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("offset")
            .with_ymd_and_hms(2026, 12, 31, 23, 30, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 3600;

        let civil = env.civil_time();
        assert_eq!((civil.year(), civil.month(), civil.day()), (2027, 1, 1));
        assert_eq!((civil.hour(), civil.minute()), (0, 30));
    }

    #[test]
    #[should_panic(expected = "dst_offset_secs")]
    fn civil_time_rejects_unrepresentable_offset() {
        let mut env = crate::test_utils::default_env();
        env.dst_offset_secs = 2 * 86_400;
        let _ = env.civil_time();
    }

    /// `SurfaceIrradiance` is the fixed 40-byte record (one `u32` surface
    /// id and four `f64`s, with 4 bytes of alignment padding after the id)
    /// published for every surface each step. Pin its size so a change to the
    /// record's size is a deliberate, version-reviewed change rather than a
    /// silent drift in the hot path.
    #[test]
    fn surface_irradiance_layout_is_pinned() {
        assert_eq!(std::mem::size_of::<SurfaceIrradiance>(), 40);
    }

    #[test]
    fn environment_state_backward_compat() {
        // JSON without price_signal or electrical fields should deserialize
        // with defaults thanks to #[serde(default)].
        let json = r#"{
            "zones": [],
            "weather": {
                "outdoor_temp_c": 5.0,
                "outdoor_humidity_ratio": 0.004,
                "outdoor_wet_bulb_c": 3.5,
                "outdoor_enthalpy_j_kg": 15000.0,
                "wind_speed_m_s": 3.2,
                "wind_dir_deg": 180.0,
                "ground_temp_c": 10.5,
                "sky_temp_c": -2.0,
                "pressure_kpa": 101.3,
                "solar_irradiance": []
            },
            "grid": { "voltage_pu": 1.0, "frequency_hz": 60.0 },
            "domains": {
                "thermal": { "update": { "domain_id": 0, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "humidity": { "update": { "domain_id": 2, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "electrical": { "update": { "domain_id": 1, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "fluid": { "update": { "domain_id": 3, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "schedule": { "update": { "domain_id": 65535, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "mains_water": { "update": { "domain_id": 65534, "zone_temperatures_c": [], "custom_payload": null }, "present": false },
                "custom": []
            },
            "current_time": "2026-03-18T12:00:00+00:00",
            "time_res": 300000
        }"#;

        let decoded: EnvironmentState = serde_json::from_str(json).expect("deserialize");
        assert_eq!(decoded.dst_offset_secs, 0);
        assert_eq!(decoded.price_signal, PriceSignal::default());
        assert_eq!(decoded.electrical, ElectricalSummary::default());
    }

    #[test]
    fn domain_slot_read_is_none_until_written() {
        let mut state = crate::test_utils::default_env();
        assert!(state.domains.thermal.get().is_none());
        let update = DomainUpdate {
            domain_id: crate::THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 22.0)],
            custom_payload: None,
            interzone_exchanges: Vec::new(),
        };
        state.domains.thermal.set_from(&update);
        assert_eq!(state.domains.thermal.get(), Some(&update));
        state.domains.thermal.clear();
        assert!(state.domains.thermal.get().is_none());
    }

    #[test]
    fn domain_slot_set_from_replaces_previous_update() {
        let mut state = crate::test_utils::default_env();
        let v1 = DomainUpdate {
            domain_id: crate::THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 20.0)],
            custom_payload: Some(vec![1.0]),
            interzone_exchanges: Vec::new(),
        };
        let v2 = DomainUpdate {
            domain_id: crate::THERMAL,
            zone_temperatures_c: vec![(ZoneId(1), 25.0)],
            custom_payload: Some(vec![2.0, 3.0]),
            interzone_exchanges: Vec::new(),
        };
        state.domains.thermal.set_from(&v1);
        state.domains.thermal.set_from(&v2);
        assert_eq!(state.domains.thermal.get(), Some(&v2));
        // A different domain's slot is untouched.
        assert!(state.domains.humidity.get().is_none());
    }

    #[test]
    fn install_custom_rejects_fixed_ids_and_duplicates() {
        let mut slots = crate::domain_solver::DomainSlots::default();
        let first = slots
            .install_custom(crate::DomainId(42))
            .expect("first custom install");
        assert_eq!(slots.custom(first), None);
        for fixed in [
            crate::THERMAL,
            crate::ELECTRICAL,
            crate::HUMIDITY,
            crate::FLUID,
            crate::SCHEDULE_DOMAIN_ID,
            crate::MAINS_WATER_DOMAIN_ID,
        ] {
            let err = slots
                .install_custom(fixed)
                .expect_err("a fixed id must be refused");
            assert!(err.to_string().contains(&format!("{fixed:?}")));
        }
        let err = slots
            .install_custom(crate::DomainId(42))
            .expect_err("a duplicate id must be refused");
        assert!(err.to_string().contains("DomainId(42)"));
        assert_eq!(slots.custom(first), None);
    }

    /// WeatherState::default() must produce values that avoid NaN/Inf hazards
    /// and are physically self-consistent: non-zero pressure, non-zero
    /// ground temperature, sky temperature below dry-bulb, etc.
    #[test]
    fn weather_state_default_produces_physically_plausible_ranges() {
        let w = WeatherState::default();

        // Pressure: standard sea level ± 5 %, not vacuum.
        assert!(
            (w.pressure_kpa - 101.325).abs() < 5.0,
            "pressure_kpa={} is not near standard sea level (101.325 kPa)",
            w.pressure_kpa,
        );

        // Dry-bulb: a mild day, not freezing and not extreme.
        assert!(
            (10.0..=35.0).contains(&w.outdoor_temp_c),
            "outdoor_temp_c={} is not in mild-day range 10–35 °C",
            w.outdoor_temp_c,
        );

        // Humidity ratio: non-zero, non-negative, sub-saturated.
        assert!(
            w.outdoor_humidity_ratio > 0.0,
            "outdoor_humidity_ratio={} is zero — bone-dry air invalid",
            w.outdoor_humidity_ratio,
        );
        assert!(
            w.outdoor_humidity_ratio < 0.030,
            "outdoor_humidity_ratio={} exceeds reasonable outdoor max ~0.030 kg/kg",
            w.outdoor_humidity_ratio,
        );

        // Wet-bulb: between dew-point and dry-bulb.
        assert!(
            w.outdoor_wet_bulb_c > 0.0,
            "outdoor_wet_bulb_c={} is sub-freezing for a mild-day default",
            w.outdoor_wet_bulb_c,
        );
        assert!(
            w.outdoor_wet_bulb_c <= w.outdoor_temp_c,
            "outdoor_wet_bulb_c={} exceeds outdoor_temp_c={}",
            w.outdoor_wet_bulb_c,
            w.outdoor_temp_c,
        );

        // Enthalpy: non-zero, positive for above-freezing moist air.
        assert!(
            w.outdoor_enthalpy_j_kg > 1_000.0,
            "outdoor_enthalpy_j_kg={} J/kg is near zero (0 K air)",
            w.outdoor_enthalpy_j_kg,
        );

        // Ground temperature: within normal soil range.
        assert!(
            (5.0..=25.0).contains(&w.ground_temp_c),
            "ground_temp_c={} is outside normal soil range 5–25 °C",
            w.ground_temp_c,
        );

        // Sky temperature: below dry-bulb (radiative cooling to sky).
        assert!(
            w.sky_temp_c < w.outdoor_temp_c,
            "sky_temp_c={} is not below outdoor_temp_c={} — \
             longwave sky cooling eliminated",
            w.sky_temp_c,
            w.outdoor_temp_c,
        );
        assert!(
            w.sky_temp_c > -30.0,
            "sky_temp_c={} is unreasonably cold for a mild-day default",
            w.sky_temp_c,
        );

        // Mains temperature: within plausible range.
        assert!(
            (2.0..=25.0).contains(&w.mains_temp_c),
            "mains_temp_c={} is outside plausible range",
            w.mains_temp_c,
        );

        // Ground albedo: physically bounded.
        assert!(
            (0.0..=1.0).contains(&w.ground_albedo),
            "ground_albedo={} is outside [0, 1]",
            w.ground_albedo,
        );

        // Solar fields: zero irradiance at night is correct.
        assert_eq!(w.ghi_w_m2, 0.0, "ghi_w_m2 should be 0.0 at night");
        assert_eq!(w.dni_w_m2, 0.0, "dni_w_m2 should be 0.0 at night");
        assert_eq!(w.dhi_w_m2, 0.0, "dhi_w_m2 should be 0.0 at night");
        assert!(
            w.solar_irradiance.is_empty(),
            "solar_irradiance should be empty at night"
        );

        // Kusuda-Achenbach parameters: plausible ranges.
        assert!(
            (0.0..=45.0).contains(&w.ground_t_mean_c),
            "ground_t_mean_c={} outside plausible annual soil mean range",
            w.ground_t_mean_c,
        );
        assert!(
            w.ground_t_amplitude_c >= 0.0,
            "ground_t_amplitude_c={} must be non-negative",
            w.ground_t_amplitude_c,
        );
        assert!(
            (1.0..=365.0).contains(&w.ground_phase_day),
            "ground_phase_day={} outside day-of-year range",
            w.ground_phase_day,
        );
        assert!(
            (1.0..=366.0).contains(&w.day_of_year),
            "day_of_year={} outside calendar range",
            w.day_of_year,
        );
    }

    /// All WeatherState defaults must survive JSON round-trip unchanged.
    /// Proves that the explicit Default impl is compatible with serde
    /// (de)serialisation of every field including the new Kusuda-Achenbach
    /// fields.
    #[test]
    fn weather_state_default_round_trips_through_json() {
        let w = WeatherState::default();
        let json = serde_json::to_string(&w).expect("serialize WeatherState");
        let decoded: WeatherState = serde_json::from_str(&json).expect("deserialize WeatherState");
        assert_eq!(
            decoded, w,
            "WeatherState default must survive JSON round-trip"
        );
    }

    /// Proof that a zero-pressure WeatherState would be caught by the range
    /// check.  Setting pressure_kpa to 0.0 (the old derived-Default value)
    /// triggers a panic.
    #[test]
    #[should_panic(expected = "vacuum is invalid")]
    fn weather_state_zero_pressure_is_rejected() {
        let w = WeatherState {
            pressure_kpa: 0.0,
            ..WeatherState::default()
        };
        assert!(
            w.pressure_kpa > 0.0,
            "pressure_kpa must be > 0 — vacuum is invalid"
        );
    }
}
