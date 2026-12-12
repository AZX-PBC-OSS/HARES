//! The DER grid-code response layer: trip tables, the frequency-droop
//! (frequency-Watt) function, and the return-to-service delay for IEEE
//! 1547-2018 categories, named 50 Hz profiles, and custom profiles.
//!
//! The layer is an explicit configuration surface: a DER (PV, battery
//! inverter, EV export) without a `der_1547` settings block behaves as the
//! pre-1547 model did (only the de-energized bus stops a grid-following
//! inverter) and warns once on the first grid excursion it declines to
//! govern. A DER with a block responds to the bus voltage and the grid
//! frequency per the standard's default shall-trip and enter-service
//! settings for its selected legacy category, named profile, or custom
//! profile, with every applicable parameter operator-settable.
//!
//! Discrete-time semantics: the standard's clearing times are continuous.
//! Each trip point is an on-delay timer (EPRI OpenDER `ConditionalDelay`,
//! Eq. 3.12.4-2..4): while the point's condition holds, the timer
//! integrates the timestep and the point trips when the accumulated time
//! reaches the clearing time. The clearing time is a maximum, so a step
//! whose accumulated time reaches it is a tripped step: with the common
//! 900 s timestep every trip-band excursion is a same-step trip, and at
//! fine timesteps the ride-through window is honored step by step. The
//! accumulation is per disturbance: a step the point's condition does not
//! hold resets its timer, and the trip spends it. The
//! return-to-service delay integrates the same way off the bus voltage and
//! frequency inside the enter-service windows.
//!
//! Each point's timer is its own: a step in two bands accumulates both, and
//! only the point that reaches its window trips the inverter, which spends
//! every timer. When several points reach their windows on the same step,
//! the trip reason is the first in the tables' fixed order (the deeper
//! point before the shallower within a class, the voltage points before the
//! frequency points), and the reported ride-through window is that point's
//! own: the standard sets each point against its own disturbance and does
//! not rank them.

use serde::{Deserialize, Serialize};

use hares_physics::constants::{
    ASNZS4777_2_ES_DELAY_S, ASNZS4777_2_ES_F_HIGH_HZ, ASNZS4777_2_ES_F_LOW_HZ,
    ASNZS4777_2_ES_V_HIGH_PU, ASNZS4777_2_ES_V_LOW_PU, ASNZS4777_2_F_LLCO_HZ,
    ASNZS4777_2_F_PMAX_HZ, ASNZS4777_2_F_PMIN_HZ, ASNZS4777_2_F_STOP_CH_HZ,
    ASNZS4777_2_F_TRANSITION_HZ, ASNZS4777_2_F_ULCO_HZ, ASNZS4777_2_OF1_TRIP_F_HZ,
    ASNZS4777_2_OF1_TRIP_T_S, ASNZS4777_2_OV1_TRIP_T_S, ASNZS4777_2_OV1_TRIP_V_PU,
    ASNZS4777_2_OV2_TRIP_T_S, ASNZS4777_2_OV2_TRIP_V_PU, ASNZS4777_2_UF1_TRIP_F_HZ,
    ASNZS4777_2_UF1_TRIP_T_S, ASNZS4777_2_UV1_TRIP_T_S, ASNZS4777_2_UV1_TRIP_V_PU,
    ASNZS4777_2_UV2_TRIP_T_S, ASNZS4777_2_UV2_TRIP_V_PU, EN50549_1_ES_DELAY_S,
    EN50549_1_ES_F_HIGH_HZ, EN50549_1_ES_F_LOW_HZ, EN50549_1_ES_V_HIGH_PU, EN50549_1_ES_V_LOW_PU,
    EN50549_1_FW_DEADBAND_OF_HZ, EN50549_1_FW_DEADBAND_UF_HZ, EN50549_1_FW_SLOPE_OF,
    EN50549_1_FW_SLOPE_UF, GRID_CODE_50HZ_NOMINAL_FREQ_HZ, GRID_CODE_50HZ_OF_WATCH_HZ,
    GRID_CODE_50HZ_UF_WATCH_HZ, GRID_CODE_50HZ_UV_WATCH_PU, IEC61727_ES_DELAY_S,
    IEC61727_ES_F_HIGH_HZ, IEC61727_ES_F_LOW_HZ, IEC61727_ES_V_HIGH_PU, IEC61727_ES_V_LOW_PU,
    IEC61727_OF1_TRIP_F_HZ, IEC61727_OF1_TRIP_T_S, IEC61727_OV1_TRIP_T_S, IEC61727_OV1_TRIP_V_PU,
    IEC61727_OV2_TRIP_T_S, IEC61727_OV2_TRIP_V_PU, IEC61727_UF1_TRIP_F_HZ, IEC61727_UF1_TRIP_T_S,
    IEC61727_UV1_TRIP_T_S, IEC61727_UV1_TRIP_V_PU, IEC61727_UV2_TRIP_T_S, IEC61727_UV2_TRIP_V_PU,
};
use hares_physics::constants::{
    IEEE1547_CAT1_UV1_TRIP_T_S, IEEE1547_CAT2_UV1_TRIP_T_S, IEEE1547_CAT3_OV1_TRIP_T_S,
    IEEE1547_CAT3_UV1_TRIP_T_S, IEEE1547_CAT3_UV1_TRIP_V_PU, IEEE1547_CAT3_UV2_TRIP_T_S,
    IEEE1547_CAT3_UV2_TRIP_V_PU, IEEE1547_CAT12_OV1_TRIP_T_S, IEEE1547_CAT12_UV1_TRIP_V_PU,
    IEEE1547_CAT12_UV2_TRIP_T_S, IEEE1547_CAT12_UV2_TRIP_V_PU, IEEE1547_ES_DELAY_S,
    IEEE1547_ES_F_HIGH_HZ, IEEE1547_ES_F_LOW_HZ, IEEE1547_ES_V_HIGH_PU, IEEE1547_ES_V_LOW_PU,
    IEEE1547_FW_DEADBAND_OF_HZ, IEEE1547_FW_DEADBAND_UF_HZ, IEEE1547_FW_SLOPE_OF,
    IEEE1547_FW_SLOPE_UF, IEEE1547_NOMINAL_FREQ_HZ, IEEE1547_OF1_TRIP_F_HZ, IEEE1547_OF1_TRIP_T_S,
    IEEE1547_OF2_TRIP_F_HZ, IEEE1547_OF2_TRIP_T_S, IEEE1547_OV1_TRIP_V_PU, IEEE1547_OV2_TRIP_T_S,
    IEEE1547_OV2_TRIP_V_PU, IEEE1547_UF1_TRIP_F_HZ, IEEE1547_UF1_TRIP_T_S, IEEE1547_UF2_TRIP_F_HZ,
    IEEE1547_UF2_TRIP_T_S,
};

use crate::HaresError;

/// Trip-condition codes published in `der1547_trip_reason` telemetry.
pub mod trip_reason {
    pub const NONE: u8 = 0;
    pub const UV2: u8 = 1;
    pub const UV1: u8 = 2;
    pub const OV1: u8 = 3;
    pub const OV2: u8 = 4;
    pub const UF2: u8 = 5;
    pub const UF1: u8 = 6;
    pub const OF1: u8 = 7;
    pub const OF2: u8 = 8;
    /// The fail-safe trip: the bus voltage or the grid frequency the
    /// step saw was non-finite, so no standard condition's band can be
    /// evaluated. The trip latches like the standard ones; the return
    /// to service waits on the enter-service windows.
    pub const INPUT_INVALID: u8 = 9;

    /// The label each telemetry code resolves to, in code order
    /// (index = the numeric code).
    pub const LABELS: [&str; 10] = [
        "none",
        "uv2",
        "uv1",
        "ov1",
        "ov2",
        "uf2",
        "uf1",
        "of1",
        "of2",
        "input_invalid",
    ];

    /// The published description of `der1547_trip_reason`: the PV, the
    /// battery and the EV declare the channel with this one text, so the
    /// code vocabulary's description cannot drift from [`LABELS`].
    pub const DESCRIPTION: &str = "The grid-code trip condition that fired: 0.0 = none, 1.0 = uv2, \
         2.0 = uv1, 3.0 = ov1, 4.0 = ov2, 5.0 = uf2, 6.0 = uf1, \
         7.0 = of1, 8.0 = of2, 9.0 = input_invalid (the bus voltage or \
         frequency was non-finite; the trip latches like the standard ones)";
}

/// The standard's abnormal-performance category a DER's default settings
/// come from. The voltage shall-trip defaults differ by category; the
/// frequency trip defaults, the frequency-droop parameters and the
/// enter-service criteria are identical across categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Der1547Category {
    #[serde(rename = "I")]
    CatI,
    #[serde(rename = "II")]
    CatII,
    #[serde(rename = "III")]
    CatIII,
}

/// A named grid-code profile, or `Custom` for a fully operator-declared
/// profile. The serde identifiers are the public contract: a profile's
/// meaning cannot drift with a rename because the serialized spelling is
/// pinned here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GridCode {
    #[serde(rename = "ieee_1547_cat_i")]
    Ieee1547CatI,
    #[serde(rename = "ieee_1547_cat_ii")]
    Ieee1547CatII,
    #[serde(rename = "ieee_1547_cat_iii")]
    Ieee1547CatIII,
    #[serde(rename = "en_50549_1")]
    En50549_1,
    #[serde(rename = "as_nzs_4777_2_2020_a2_region_a")]
    AsNzs4777_2RegionA,
    #[serde(rename = "iec_61727")]
    Iec61727,
    #[serde(rename = "custom")]
    Custom,
}

impl GridCode {
    /// The serde identifier the profile is written as in configuration;
    /// the error surface names the profile with it.
    pub fn as_str(self) -> &'static str {
        match self {
            GridCode::Ieee1547CatI => "ieee_1547_cat_i",
            GridCode::Ieee1547CatII => "ieee_1547_cat_ii",
            GridCode::Ieee1547CatIII => "ieee_1547_cat_iii",
            GridCode::En50549_1 => "en_50549_1",
            GridCode::AsNzs4777_2RegionA => "as_nzs_4777_2_2020_a2_region_a",
            GridCode::Iec61727 => "iec_61727",
            GridCode::Custom => "custom",
        }
    }
}

/// The DER technology the profile governs: a non-synchronous generation
/// inverter (PV) or an energy-storage inverter (battery, EV export). The
/// technology selects a profile's frequency-Watt reference and, for
/// AS/NZS 4777.2, the generation or storage response curve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Der1547Technology {
    #[default]
    NonSynchronous,
    EnergyStorage,
}

/// The per-unit reference an over-frequency droop ramp is scaled by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DroopPowerReference {
    /// The inverter's active-power rating (`P_max`): the ramp scales the
    /// full per-unit delta.
    #[default]
    RatedPower,
    /// The pre-disturbance output (`P_M`): the ramp scales by the latched
    /// operating point, so a partly loaded inverter's curtailment is
    /// proportional to what it was delivering.
    FrozenPower,
}

/// The stateless frequency-Watt response shape a profile selects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FrequencyResponseKind {
    /// No frequency-Watt response (IEC 61727).
    Disabled,
    /// The IEEE 1547 / EN 50549-1 linear droop beyond a deadband.
    #[default]
    Generic,
    /// The AS/NZS 4777.2 generation response (under-frequency ramp toward
    /// `P_max`; over-frequency ramp toward zero).
    AsNzsGeneration,
    /// The AS/NZS 4777.2 energy-storage response (charge curtailment
    /// below `f_stop-ch`, discharge curtailment above `f_ULCO`, and a
    /// charge ramp toward the configured floor above `f_transition`).
    AsNzsStorage,
}

/// One shall-trip point: the condition's threshold and the maximum
/// clearing time the standard grants (the ride-through window the default
/// setting gives the disturbance).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TripPoint {
    pub threshold: f64,
    pub clearing_s: f64,
}

/// The resolved grid-code response tables: the profile's defaults with
/// any applicable operator overrides applied. Built by
/// [`Der1547Settings::resolve_tables`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Der1547Tables {
    /// The declared nominal service frequency the profile's frequency
    /// thresholds, droop deadbands and droop slope denominators are written
    /// against, in Hz. 60 Hz unless the operator overrides it.
    pub nominal_freq_hz: f64,
    /// Under-voltage point 1: trip when V < `uv1_v` sustained `uv1_t` s
    /// (the sustained-sag ride-through window).
    pub uv1: TripPoint,
    /// Under-voltage point 2: trip when V < `uv2_v` sustained `uv2_t` s
    /// (the deep-sag window).
    pub uv2: TripPoint,
    /// Over-voltage point 1: trip when V > `ov1_v` sustained `ov1_t` s.
    pub ov1: TripPoint,
    /// Over-voltage point 2: trip when V > `ov2_v` sustained `ov2_t` s.
    pub ov2: TripPoint,
    /// Under-frequency point 1: trip when f < `uf1_hz` sustained `uf1_t` s.
    pub uf1: TripPoint,
    /// Under-frequency point 2: trip when f < `uf2_hz` sustained `uf2_t` s.
    pub uf2: TripPoint,
    /// Over-frequency point 1: trip when f > `of1_hz` sustained `of1_t` s.
    pub of1: TripPoint,
    /// Over-frequency point 2: trip when f > `of2_hz` sustained `of2_t` s.
    pub of2: TripPoint,
    /// Frequency-droop deadband, over-frequency side, in Hz: no power
    /// adjustment while f <= nominal + `fw_db_of`.
    pub fw_db_of: f64,
    /// Frequency-droop deadband, under-frequency side, in Hz.
    pub fw_db_uf: f64,
    /// Frequency-droop slope, over-frequency side [pu power per pu
    /// frequency beyond the deadband edge].
    pub fw_k_of: f64,
    /// Frequency-droop slope, under-frequency side.
    pub fw_k_uf: f64,
    /// Enter-service voltage window, in per unit: a tripped inverter accumulates
    /// return time only while `es_v_low <= V <= es_v_high`.
    pub es_v_low: f64,
    pub es_v_high: f64,
    /// Enter-service frequency window, in Hz.
    pub es_f_low: f64,
    pub es_f_high: f64,
    /// Enter-service minimum delay, in seconds: the inverter re-energizes on the
    /// first step whose accumulated in-window time reaches it.
    pub es_delay_s: f64,
    /// The per-unit reference an over-frequency droop ramp scales by.
    pub fw_of_ref: DroopPowerReference,
    /// The stateless frequency-Watt response shape the profile selects.
    pub frequency_response: FrequencyResponseKind,
}

/// The operator-settable grid-code surface for one DER. Most fields name
/// the standard parameter they override. A field left `None` takes the
/// selected profile's default where that profile supplies one. Values are
/// validated at resolution ([`Der1547Settings::resolve_tables`]): an out-of-range or
/// non-finite override is a configuration error naming the parameter, never
/// a silent clamp.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Der1547Overrides {
    pub uv1_v: Option<f64>,
    pub uv1_s: Option<f64>,
    pub uv2_v: Option<f64>,
    pub uv2_s: Option<f64>,
    pub ov1_v: Option<f64>,
    pub ov1_s: Option<f64>,
    pub ov2_v: Option<f64>,
    pub ov2_s: Option<f64>,
    /// The declared nominal service frequency the profile is written
    /// against, in Hz. Legacy categories default to 60 Hz and require every
    /// frequency threshold and enter-service bound when overridden to a
    /// non-60 Hz nominal; named profiles reject this field and `custom`
    /// requires it.
    pub nominal_freq_hz: Option<f64>,
    pub uf1_hz: Option<f64>,
    pub uf1_s: Option<f64>,
    pub uf2_hz: Option<f64>,
    pub uf2_s: Option<f64>,
    pub of1_hz: Option<f64>,
    pub of1_s: Option<f64>,
    pub of2_hz: Option<f64>,
    pub of2_s: Option<f64>,
    pub fw_db_of_hz: Option<f64>,
    pub fw_db_uf_hz: Option<f64>,
    pub fw_k_of: Option<f64>,
    pub fw_k_uf: Option<f64>,
    pub es_v_low_pu: Option<f64>,
    pub es_v_high_pu: Option<f64>,
    pub es_f_low_hz: Option<f64>,
    pub es_f_high_hz: Option<f64>,
    pub es_delay_s: Option<f64>,
    /// The per-unit reference an over-frequency droop ramp scales by.
    /// `None` takes the profile's default (`RatedPower`, except
    /// EN 50549-1's non-synchronous LFSM-O reference, which is
    /// `FrozenPower`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fw_of_ref: Option<DroopPowerReference>,
}

/// A DER's grid-code configuration: exactly one of the legacy
/// `category` (an IEEE 1547-2018 abnormal-performance category) or a
/// `grid_code` (a named profile, or `custom` for a fully declared one),
/// plus optional parameter overrides. Stored on the equipment config
/// (`der_1547`); `None` means the layer is not configured and the DER
/// behaves as the pre-1547 model did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Der1547Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<Der1547Category>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_code: Option<GridCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<Der1547Overrides>,
}

/// The deserialization shadow: it enforces the unknown-field contract and
/// leaves the exactly-one-of check to the hand-written `Deserialize`, so
/// supplying both `category` and `grid_code` or neither is a
/// deserialization error rather than a silently resolved ambiguity.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Der1547SettingsShadow {
    #[serde(default)]
    category: Option<Der1547Category>,
    #[serde(default)]
    grid_code: Option<GridCode>,
    #[serde(default)]
    overrides: Option<Der1547Overrides>,
}

impl<'de> Deserialize<'de> for Der1547Settings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let shadow = Der1547SettingsShadow::deserialize(deserializer)?;
        match (shadow.category, shadow.grid_code) {
            (Some(category), None) => Ok(Self {
                category: Some(category),
                grid_code: None,
                overrides: shadow.overrides,
            }),
            (None, Some(grid_code)) => Ok(Self {
                category: None,
                grid_code: Some(grid_code),
                overrides: shadow.overrides,
            }),
            (Some(_), Some(_)) => Err(serde::de::Error::custom(
                "der_1547 must set exactly one of `category` or `grid_code`; both were supplied",
            )),
            (None, None) => Err(serde::de::Error::custom(
                "der_1547 must set exactly one of `category` or `grid_code`; neither was supplied",
            )),
        }
    }
}

impl Der1547Settings {
    /// The legacy category-only settings, with no overrides. Serializes
    /// byte-for-byte as the historical `{"category":"II"}` shape.
    pub fn from_category(category: Der1547Category) -> Self {
        Self {
            category: Some(category),
            grid_code: None,
            overrides: None,
        }
    }

    /// A named or `custom` grid-code profile, with no overrides.
    pub fn from_grid_code(grid_code: GridCode) -> Self {
        Self {
            category: None,
            grid_code: Some(grid_code),
            overrides: None,
        }
    }

    /// The tables this settings block resolves to for a non-synchronous
    /// generation inverter. The compatibility entry point; a storage
    /// inverter resolves through [`Der1547Settings::resolve_tables_for`].
    ///
    /// # Errors
    ///
    /// As [`Der1547Settings::resolve_tables_for`].
    pub fn resolve_tables(&self, owner: &str) -> crate::Result<Der1547Tables> {
        self.resolve_tables_for(Der1547Technology::NonSynchronous, owner)
    }

    /// The tables this settings block resolves to for the given
    /// technology: the profile's default shall-trip, frequency-droop and
    /// enter-service settings with the operator's overrides applied on top.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when the settings set neither or both of
    /// `category` and `grid_code`; when an override is non-finite or
    /// outside the value's physical range (a voltage threshold must be
    /// positive; a clearing time or delay must be non-negative; a droop
    /// slope must be positive; the enter-service window's low bound must
    /// not exceed its high bound); when a named profile is given an
    /// override it does not accept (a pinned nominal frequency, the
    /// frequency-Watt parameters of a profile that does not use them, or
    /// stage-2 frequency overrides on a single-stage profile);
    /// when a profile's mandatory fields are incomplete (one error naming
    /// every absent field); when IEC 61727 is attached to an energy-storage
    /// inverter; or when the resolved frequency thresholds and
    /// enter-service window do not satisfy the profile's ordering
    /// invariants.
    pub fn resolve_tables_for(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        match (self.category, self.grid_code) {
            (Some(category), None) => self.resolve_ieee(category, true, owner),
            (None, Some(grid_code)) => self.resolve_grid_code(grid_code, technology, owner),
            (Some(_), Some(_)) => Err(HaresError::Equipment(format!(
                "{owner}: der_1547 must set exactly one of `category` or `grid_code`; \
                 both were supplied"
            ))),
            (None, None) => Err(HaresError::Equipment(format!(
                "{owner}: der_1547 must set exactly one of `category` or `grid_code`; \
                 neither was supplied"
            ))),
        }
    }

    /// The profile a `grid_code` selects, dispatched by profile.
    fn resolve_grid_code(
        &self,
        grid_code: GridCode,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        match grid_code {
            GridCode::Ieee1547CatI => self.resolve_ieee(Der1547Category::CatI, false, owner),
            GridCode::Ieee1547CatII => self.resolve_ieee(Der1547Category::CatII, false, owner),
            GridCode::Ieee1547CatIII => self.resolve_ieee(Der1547Category::CatIII, false, owner),
            GridCode::En50549_1 => self.resolve_en50549_1(technology, owner),
            GridCode::AsNzs4777_2RegionA => self.resolve_as_nzs(technology, owner),
            GridCode::Iec61727 => self.resolve_iec61727(technology, owner),
            GridCode::Custom => self.resolve_custom(owner),
        }
    }

    /// An IEEE 1547-2018 category profile. The legacy `category` path allows
    /// the historical `nominal_freq_hz` override; a named `grid_code` pins
    /// its 60 Hz nominal and directs a non-60 Hz service to `custom`.
    fn resolve_ieee(
        &self,
        category: Der1547Category,
        allow_nominal: bool,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        let o = self.overrides.as_ref();
        if !allow_nominal && o.and_then(|x| x.nominal_freq_hz).is_some() {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 grid_code pins its nominal frequency; set \
                 overrides.nominal_freq_hz only with grid_code = \"custom\""
            )));
        }
        let (uv1_v_d, uv1_t_d, uv2_v_d, uv2_t_d, ov1_t_d) = match category {
            Der1547Category::CatI => (
                IEEE1547_CAT12_UV1_TRIP_V_PU,
                IEEE1547_CAT1_UV1_TRIP_T_S,
                IEEE1547_CAT12_UV2_TRIP_V_PU,
                IEEE1547_CAT12_UV2_TRIP_T_S,
                IEEE1547_CAT12_OV1_TRIP_T_S,
            ),
            Der1547Category::CatII => (
                IEEE1547_CAT12_UV1_TRIP_V_PU,
                IEEE1547_CAT2_UV1_TRIP_T_S,
                IEEE1547_CAT12_UV2_TRIP_V_PU,
                IEEE1547_CAT12_UV2_TRIP_T_S,
                IEEE1547_CAT12_OV1_TRIP_T_S,
            ),
            Der1547Category::CatIII => (
                IEEE1547_CAT3_UV1_TRIP_V_PU,
                IEEE1547_CAT3_UV1_TRIP_T_S,
                IEEE1547_CAT3_UV2_TRIP_V_PU,
                IEEE1547_CAT3_UV2_TRIP_T_S,
                IEEE1547_CAT3_OV1_TRIP_T_S,
            ),
        };

        let tables = Der1547Tables {
            nominal_freq_hz: pick(o.and_then(|x| x.nominal_freq_hz), IEEE1547_NOMINAL_FREQ_HZ),
            uv1: TripPoint {
                threshold: pick(o.and_then(|x| x.uv1_v), uv1_v_d),
                clearing_s: pick(o.and_then(|x| x.uv1_s), uv1_t_d),
            },
            uv2: TripPoint {
                threshold: pick(o.and_then(|x| x.uv2_v), uv2_v_d),
                clearing_s: pick(o.and_then(|x| x.uv2_s), uv2_t_d),
            },
            ov1: TripPoint {
                threshold: pick(o.and_then(|x| x.ov1_v), IEEE1547_OV1_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov1_s), ov1_t_d),
            },
            ov2: TripPoint {
                threshold: pick(o.and_then(|x| x.ov2_v), IEEE1547_OV2_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov2_s), IEEE1547_OV2_TRIP_T_S),
            },
            uf1: TripPoint {
                threshold: pick(o.and_then(|x| x.uf1_hz), IEEE1547_UF1_TRIP_F_HZ),
                clearing_s: pick(o.and_then(|x| x.uf1_s), IEEE1547_UF1_TRIP_T_S),
            },
            uf2: TripPoint {
                threshold: pick(o.and_then(|x| x.uf2_hz), IEEE1547_UF2_TRIP_F_HZ),
                clearing_s: pick(o.and_then(|x| x.uf2_s), IEEE1547_UF2_TRIP_T_S),
            },
            of1: TripPoint {
                threshold: pick(o.and_then(|x| x.of1_hz), IEEE1547_OF1_TRIP_F_HZ),
                clearing_s: pick(o.and_then(|x| x.of1_s), IEEE1547_OF1_TRIP_T_S),
            },
            of2: TripPoint {
                threshold: pick(o.and_then(|x| x.of2_hz), IEEE1547_OF2_TRIP_F_HZ),
                clearing_s: pick(o.and_then(|x| x.of2_s), IEEE1547_OF2_TRIP_T_S),
            },
            fw_db_of: pick(o.and_then(|x| x.fw_db_of_hz), IEEE1547_FW_DEADBAND_OF_HZ),
            fw_db_uf: pick(o.and_then(|x| x.fw_db_uf_hz), IEEE1547_FW_DEADBAND_UF_HZ),
            fw_k_of: pick(o.and_then(|x| x.fw_k_of), IEEE1547_FW_SLOPE_OF),
            fw_k_uf: pick(o.and_then(|x| x.fw_k_uf), IEEE1547_FW_SLOPE_UF),
            es_v_low: pick(o.and_then(|x| x.es_v_low_pu), IEEE1547_ES_V_LOW_PU),
            es_v_high: pick(o.and_then(|x| x.es_v_high_pu), IEEE1547_ES_V_HIGH_PU),
            es_f_low: pick(o.and_then(|x| x.es_f_low_hz), IEEE1547_ES_F_LOW_HZ),
            es_f_high: pick(o.and_then(|x| x.es_f_high_hz), IEEE1547_ES_F_HIGH_HZ),
            es_delay_s: pick(o.and_then(|x| x.es_delay_s), IEEE1547_ES_DELAY_S),
            fw_of_ref: o.and_then(|x| x.fw_of_ref).unwrap_or_default(),
            frequency_response: FrequencyResponseKind::Generic,
        };
        // A non-60 Hz nominal is a different grid code, not a tweak of the
        // 60 Hz defaults: the frequency thresholds and enter-service bounds
        // default to 60 Hz values, so leaving any of them unset would mix a
        // 50 Hz nominal with 60 Hz trip points. Fail closed and name every
        // field the operator still has to declare before running cross-field
        // ordering checks against defaulted 60 Hz anchors. A named profile
        // supplies its own frequency defaults, so this check belongs to the
        // legacy category path alone.
        if (tables.nominal_freq_hz - IEEE1547_NOMINAL_FREQ_HZ).abs() > 1e-6 {
            let declared = [
                ("uf2_hz", o.and_then(|x| x.uf2_hz)),
                ("uf1_hz", o.and_then(|x| x.uf1_hz)),
                ("of1_hz", o.and_then(|x| x.of1_hz)),
                ("of2_hz", o.and_then(|x| x.of2_hz)),
                ("es_f_low_hz", o.and_then(|x| x.es_f_low_hz)),
                ("es_f_high_hz", o.and_then(|x| x.es_f_high_hz)),
            ];
            let missing: Vec<&str> = declared
                .iter()
                .filter(|(_, value)| value.is_none())
                .map(|(name, _)| *name)
                .collect();
            if !missing.is_empty() {
                return Err(HaresError::Equipment(format!(
                    "{owner}: der_1547 nominal_freq_hz {} requires explicit \
                     frequency overrides; missing: {}",
                    tables.nominal_freq_hz,
                    missing.join(", ")
                )));
            }
        }
        tables.validate(owner)?;
        Ok(tables)
    }

    /// EN 50549-1: the 50 Hz LFSM profile. Its interface-protection
    /// thresholds are DSO-delegated and pinned by no default, so every one
    /// of the sixteen fields is mandatory; the LFSM-O reference is
    /// `FrozenPower` (`P_M`) for a non-synchronous generator and
    /// `RatedPower` (`P_max`) for storage.
    fn resolve_en50549_1(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        let o = self.overrides.as_ref();
        reject_named_nominal(o, GridCode::En50549_1, owner)?;
        require_fields(owner, GridCode::En50549_1, &interface_protection_fields(o))?;
        let default_ref = match technology {
            Der1547Technology::NonSynchronous => DroopPowerReference::FrozenPower,
            Der1547Technology::EnergyStorage => DroopPowerReference::RatedPower,
        };
        let tables = Der1547Tables {
            nominal_freq_hz: GRID_CODE_50HZ_NOMINAL_FREQ_HZ,
            uv1: TripPoint {
                threshold: required(o.and_then(|x| x.uv1_v), "uv1_v"),
                clearing_s: required(o.and_then(|x| x.uv1_s), "uv1_s"),
            },
            uv2: TripPoint {
                threshold: required(o.and_then(|x| x.uv2_v), "uv2_v"),
                clearing_s: required(o.and_then(|x| x.uv2_s), "uv2_s"),
            },
            ov1: TripPoint {
                threshold: required(o.and_then(|x| x.ov1_v), "ov1_v"),
                clearing_s: required(o.and_then(|x| x.ov1_s), "ov1_s"),
            },
            ov2: TripPoint {
                threshold: required(o.and_then(|x| x.ov2_v), "ov2_v"),
                clearing_s: required(o.and_then(|x| x.ov2_s), "ov2_s"),
            },
            uf1: TripPoint {
                threshold: required(o.and_then(|x| x.uf1_hz), "uf1_hz"),
                clearing_s: required(o.and_then(|x| x.uf1_s), "uf1_s"),
            },
            uf2: TripPoint {
                threshold: required(o.and_then(|x| x.uf2_hz), "uf2_hz"),
                clearing_s: required(o.and_then(|x| x.uf2_s), "uf2_s"),
            },
            of1: TripPoint {
                threshold: required(o.and_then(|x| x.of1_hz), "of1_hz"),
                clearing_s: required(o.and_then(|x| x.of1_s), "of1_s"),
            },
            of2: TripPoint {
                threshold: required(o.and_then(|x| x.of2_hz), "of2_hz"),
                clearing_s: required(o.and_then(|x| x.of2_s), "of2_s"),
            },
            fw_db_of: pick(o.and_then(|x| x.fw_db_of_hz), EN50549_1_FW_DEADBAND_OF_HZ),
            fw_db_uf: pick(o.and_then(|x| x.fw_db_uf_hz), EN50549_1_FW_DEADBAND_UF_HZ),
            fw_k_of: pick(o.and_then(|x| x.fw_k_of), EN50549_1_FW_SLOPE_OF),
            fw_k_uf: pick(o.and_then(|x| x.fw_k_uf), EN50549_1_FW_SLOPE_UF),
            es_v_low: pick(o.and_then(|x| x.es_v_low_pu), EN50549_1_ES_V_LOW_PU),
            es_v_high: pick(o.and_then(|x| x.es_v_high_pu), EN50549_1_ES_V_HIGH_PU),
            es_f_low: pick(o.and_then(|x| x.es_f_low_hz), EN50549_1_ES_F_LOW_HZ),
            es_f_high: pick(o.and_then(|x| x.es_f_high_hz), EN50549_1_ES_F_HIGH_HZ),
            es_delay_s: pick(o.and_then(|x| x.es_delay_s), EN50549_1_ES_DELAY_S),
            fw_of_ref: o.and_then(|x| x.fw_of_ref).unwrap_or(default_ref),
            frequency_response: FrequencyResponseKind::Generic,
        };
        tables.validate(owner)?;
        Ok(tables)
    }

    /// AS/NZS 4777.2:2020 Amd 2 Region A: the single-stage 50 Hz profile.
    /// Its frequency response is the standard's own curve, selected by
    /// technology, so the generic frequency-Watt parameters are inapplicable.
    fn resolve_as_nzs(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        let o = self.overrides.as_ref();
        reject_named_nominal(o, GridCode::AsNzs4777_2RegionA, owner)?;
        reject_fw_overrides(o, GridCode::AsNzs4777_2RegionA, owner)?;
        reject_stage2_freq_overrides(o, GridCode::AsNzs4777_2RegionA, owner)?;
        let frequency_response = match technology {
            Der1547Technology::NonSynchronous => FrequencyResponseKind::AsNzsGeneration,
            Der1547Technology::EnergyStorage => FrequencyResponseKind::AsNzsStorage,
        };
        let uf1 = TripPoint {
            threshold: pick(o.and_then(|x| x.uf1_hz), ASNZS4777_2_UF1_TRIP_F_HZ),
            clearing_s: pick(o.and_then(|x| x.uf1_s), ASNZS4777_2_UF1_TRIP_T_S),
        };
        let of1 = TripPoint {
            threshold: pick(o.and_then(|x| x.of1_hz), ASNZS4777_2_OF1_TRIP_F_HZ),
            clearing_s: pick(o.and_then(|x| x.of1_s), ASNZS4777_2_OF1_TRIP_T_S),
        };
        let tables = Der1547Tables {
            nominal_freq_hz: GRID_CODE_50HZ_NOMINAL_FREQ_HZ,
            uv1: TripPoint {
                threshold: pick(o.and_then(|x| x.uv1_v), ASNZS4777_2_UV1_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.uv1_s), ASNZS4777_2_UV1_TRIP_T_S),
            },
            uv2: TripPoint {
                threshold: pick(o.and_then(|x| x.uv2_v), ASNZS4777_2_UV2_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.uv2_s), ASNZS4777_2_UV2_TRIP_T_S),
            },
            ov1: TripPoint {
                threshold: pick(o.and_then(|x| x.ov1_v), ASNZS4777_2_OV1_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov1_s), ASNZS4777_2_OV1_TRIP_T_S),
            },
            ov2: TripPoint {
                threshold: pick(o.and_then(|x| x.ov2_v), ASNZS4777_2_OV2_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov2_s), ASNZS4777_2_OV2_TRIP_T_S),
            },
            uf1,
            uf2: uf1,
            of1,
            of2: of1,
            fw_db_of: IEEE1547_FW_DEADBAND_OF_HZ,
            fw_db_uf: IEEE1547_FW_DEADBAND_UF_HZ,
            fw_k_of: IEEE1547_FW_SLOPE_OF,
            fw_k_uf: IEEE1547_FW_SLOPE_UF,
            es_v_low: pick(o.and_then(|x| x.es_v_low_pu), ASNZS4777_2_ES_V_LOW_PU),
            es_v_high: pick(o.and_then(|x| x.es_v_high_pu), ASNZS4777_2_ES_V_HIGH_PU),
            es_f_low: pick(o.and_then(|x| x.es_f_low_hz), ASNZS4777_2_ES_F_LOW_HZ),
            es_f_high: pick(o.and_then(|x| x.es_f_high_hz), ASNZS4777_2_ES_F_HIGH_HZ),
            es_delay_s: pick(o.and_then(|x| x.es_delay_s), ASNZS4777_2_ES_DELAY_S),
            fw_of_ref: DroopPowerReference::RatedPower,
            frequency_response,
        };
        tables.validate(owner)?;
        Ok(tables)
    }

    /// IEC 61727:2004: the single-stage PV-only 50 Hz profile. It has no
    /// frequency-Watt function, so it cannot govern storage and rejects the
    /// frequency-Watt parameters.
    fn resolve_iec61727(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<Der1547Tables> {
        if technology == Der1547Technology::EnergyStorage {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 grid_code \"iec_61727\" is a \
                 non-synchronous-generation profile and cannot govern an \
                 energy-storage inverter"
            )));
        }
        let o = self.overrides.as_ref();
        reject_named_nominal(o, GridCode::Iec61727, owner)?;
        reject_fw_overrides(o, GridCode::Iec61727, owner)?;
        reject_stage2_freq_overrides(o, GridCode::Iec61727, owner)?;
        let uf1 = TripPoint {
            threshold: pick(o.and_then(|x| x.uf1_hz), IEC61727_UF1_TRIP_F_HZ),
            clearing_s: pick(o.and_then(|x| x.uf1_s), IEC61727_UF1_TRIP_T_S),
        };
        let of1 = TripPoint {
            threshold: pick(o.and_then(|x| x.of1_hz), IEC61727_OF1_TRIP_F_HZ),
            clearing_s: pick(o.and_then(|x| x.of1_s), IEC61727_OF1_TRIP_T_S),
        };
        let tables = Der1547Tables {
            nominal_freq_hz: GRID_CODE_50HZ_NOMINAL_FREQ_HZ,
            uv1: TripPoint {
                threshold: pick(o.and_then(|x| x.uv1_v), IEC61727_UV1_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.uv1_s), IEC61727_UV1_TRIP_T_S),
            },
            uv2: TripPoint {
                threshold: pick(o.and_then(|x| x.uv2_v), IEC61727_UV2_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.uv2_s), IEC61727_UV2_TRIP_T_S),
            },
            ov1: TripPoint {
                threshold: pick(o.and_then(|x| x.ov1_v), IEC61727_OV1_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov1_s), IEC61727_OV1_TRIP_T_S),
            },
            ov2: TripPoint {
                threshold: pick(o.and_then(|x| x.ov2_v), IEC61727_OV2_TRIP_V_PU),
                clearing_s: pick(o.and_then(|x| x.ov2_s), IEC61727_OV2_TRIP_T_S),
            },
            uf1,
            uf2: uf1,
            of1,
            of2: of1,
            fw_db_of: IEEE1547_FW_DEADBAND_OF_HZ,
            fw_db_uf: IEEE1547_FW_DEADBAND_UF_HZ,
            fw_k_of: IEEE1547_FW_SLOPE_OF,
            fw_k_uf: IEEE1547_FW_SLOPE_UF,
            es_v_low: pick(o.and_then(|x| x.es_v_low_pu), IEC61727_ES_V_LOW_PU),
            es_v_high: pick(o.and_then(|x| x.es_v_high_pu), IEC61727_ES_V_HIGH_PU),
            es_f_low: pick(o.and_then(|x| x.es_f_low_hz), IEC61727_ES_F_LOW_HZ),
            es_f_high: pick(o.and_then(|x| x.es_f_high_hz), IEC61727_ES_F_HIGH_HZ),
            es_delay_s: pick(o.and_then(|x| x.es_delay_s), IEC61727_ES_DELAY_S),
            fw_of_ref: DroopPowerReference::RatedPower,
            frequency_response: FrequencyResponseKind::Disabled,
        };
        tables.validate(owner)?;
        Ok(tables)
    }

    /// `custom`: every one of the twenty-six core fields is mandatory, so a
    /// custom profile can never inherit a 50 Hz trip point from a 60 Hz
    /// default. `fw_of_ref` alone keeps a default (`RatedPower`).
    fn resolve_custom(&self, owner: &str) -> crate::Result<Der1547Tables> {
        let o = self.overrides.as_ref();
        require_fields(owner, GridCode::Custom, &core_fields(o))?;
        let tables = Der1547Tables {
            nominal_freq_hz: required(o.and_then(|x| x.nominal_freq_hz), "nominal_freq_hz"),
            uv1: TripPoint {
                threshold: required(o.and_then(|x| x.uv1_v), "uv1_v"),
                clearing_s: required(o.and_then(|x| x.uv1_s), "uv1_s"),
            },
            uv2: TripPoint {
                threshold: required(o.and_then(|x| x.uv2_v), "uv2_v"),
                clearing_s: required(o.and_then(|x| x.uv2_s), "uv2_s"),
            },
            ov1: TripPoint {
                threshold: required(o.and_then(|x| x.ov1_v), "ov1_v"),
                clearing_s: required(o.and_then(|x| x.ov1_s), "ov1_s"),
            },
            ov2: TripPoint {
                threshold: required(o.and_then(|x| x.ov2_v), "ov2_v"),
                clearing_s: required(o.and_then(|x| x.ov2_s), "ov2_s"),
            },
            uf1: TripPoint {
                threshold: required(o.and_then(|x| x.uf1_hz), "uf1_hz"),
                clearing_s: required(o.and_then(|x| x.uf1_s), "uf1_s"),
            },
            uf2: TripPoint {
                threshold: required(o.and_then(|x| x.uf2_hz), "uf2_hz"),
                clearing_s: required(o.and_then(|x| x.uf2_s), "uf2_s"),
            },
            of1: TripPoint {
                threshold: required(o.and_then(|x| x.of1_hz), "of1_hz"),
                clearing_s: required(o.and_then(|x| x.of1_s), "of1_s"),
            },
            of2: TripPoint {
                threshold: required(o.and_then(|x| x.of2_hz), "of2_hz"),
                clearing_s: required(o.and_then(|x| x.of2_s), "of2_s"),
            },
            fw_db_of: required(o.and_then(|x| x.fw_db_of_hz), "fw_db_of_hz"),
            fw_db_uf: required(o.and_then(|x| x.fw_db_uf_hz), "fw_db_uf_hz"),
            fw_k_of: required(o.and_then(|x| x.fw_k_of), "fw_k_of"),
            fw_k_uf: required(o.and_then(|x| x.fw_k_uf), "fw_k_uf"),
            es_v_low: required(o.and_then(|x| x.es_v_low_pu), "es_v_low_pu"),
            es_v_high: required(o.and_then(|x| x.es_v_high_pu), "es_v_high_pu"),
            es_f_low: required(o.and_then(|x| x.es_f_low_hz), "es_f_low_hz"),
            es_f_high: required(o.and_then(|x| x.es_f_high_hz), "es_f_high_hz"),
            es_delay_s: required(o.and_then(|x| x.es_delay_s), "es_delay_s"),
            fw_of_ref: o.and_then(|x| x.fw_of_ref).unwrap_or_default(),
            frequency_response: FrequencyResponseKind::Generic,
        };
        tables.validate(owner)?;
        Ok(tables)
    }
}

/// The sixteen DSO interface-protection fields EN 50549-1 delegates to the
/// operator, in declaration order.
fn interface_protection_fields(o: Option<&Der1547Overrides>) -> [(&'static str, Option<f64>); 16] {
    [
        ("uv1_v", o.and_then(|x| x.uv1_v)),
        ("uv1_s", o.and_then(|x| x.uv1_s)),
        ("uv2_v", o.and_then(|x| x.uv2_v)),
        ("uv2_s", o.and_then(|x| x.uv2_s)),
        ("ov1_v", o.and_then(|x| x.ov1_v)),
        ("ov1_s", o.and_then(|x| x.ov1_s)),
        ("ov2_v", o.and_then(|x| x.ov2_v)),
        ("ov2_s", o.and_then(|x| x.ov2_s)),
        ("uf1_hz", o.and_then(|x| x.uf1_hz)),
        ("uf1_s", o.and_then(|x| x.uf1_s)),
        ("uf2_hz", o.and_then(|x| x.uf2_hz)),
        ("uf2_s", o.and_then(|x| x.uf2_s)),
        ("of1_hz", o.and_then(|x| x.of1_hz)),
        ("of1_s", o.and_then(|x| x.of1_s)),
        ("of2_hz", o.and_then(|x| x.of2_hz)),
        ("of2_s", o.and_then(|x| x.of2_s)),
    ]
}

/// The twenty-six core fields a `custom` profile must declare: the nominal
/// frequency, the sixteen interface-protection fields, the four
/// frequency-Watt parameters, and the five enter-service parameters.
fn core_fields(o: Option<&Der1547Overrides>) -> [(&'static str, Option<f64>); 26] {
    let ip = interface_protection_fields(o);
    [
        ("nominal_freq_hz", o.and_then(|x| x.nominal_freq_hz)),
        ip[0],
        ip[1],
        ip[2],
        ip[3],
        ip[4],
        ip[5],
        ip[6],
        ip[7],
        ip[8],
        ip[9],
        ip[10],
        ip[11],
        ip[12],
        ip[13],
        ip[14],
        ip[15],
        ("fw_db_of_hz", o.and_then(|x| x.fw_db_of_hz)),
        ("fw_db_uf_hz", o.and_then(|x| x.fw_db_uf_hz)),
        ("fw_k_of", o.and_then(|x| x.fw_k_of)),
        ("fw_k_uf", o.and_then(|x| x.fw_k_uf)),
        ("es_v_low_pu", o.and_then(|x| x.es_v_low_pu)),
        ("es_v_high_pu", o.and_then(|x| x.es_v_high_pu)),
        ("es_f_low_hz", o.and_then(|x| x.es_f_low_hz)),
        ("es_f_high_hz", o.and_then(|x| x.es_f_high_hz)),
        ("es_delay_s", o.and_then(|x| x.es_delay_s)),
    ]
}

/// Fails closed when any required field is absent, naming every one in a
/// single error so the operator can complete the profile in one pass.
fn require_fields(
    owner: &str,
    profile: GridCode,
    fields: &[(&'static str, Option<f64>)],
) -> crate::Result<()> {
    let missing: Vec<&str> = fields
        .iter()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| *name)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(HaresError::Equipment(format!(
            "{owner}: der_1547 grid_code \"{}\" requires every field; missing: {}",
            profile.as_str(),
            missing.join(", ")
        )))
    }
}

/// The override-or-default selector the preset resolvers share.
fn pick(override_value: Option<f64>, default: f64) -> f64 {
    override_value.unwrap_or(default)
}

/// A required field the completeness guard has verified present. The guard
/// runs immediately before the extraction, so the absence is unreachable;
/// `name` names the invariant if it ever is.
fn required(field: Option<f64>, name: &'static str) -> f64 {
    field.expect(name)
}

/// Rejects the pinned-nominal override on a named profile, directing a
/// non-standard service frequency to `custom`.
fn reject_named_nominal(
    o: Option<&Der1547Overrides>,
    profile: GridCode,
    owner: &str,
) -> crate::Result<()> {
    if o.and_then(|x| x.nominal_freq_hz).is_some() {
        return Err(HaresError::Equipment(format!(
            "{owner}: der_1547 grid_code \"{}\" pins its nominal frequency; \
             set overrides.nominal_freq_hz only with grid_code = \"custom\"",
            profile.as_str()
        )));
    }
    Ok(())
}

/// Rejects the generic frequency-Watt parameters on a profile whose response
/// is fixed by the standard (AS/NZS 4777.2) or disabled (IEC 61727), so a
/// supplied parameter is never silently ignored.
fn reject_fw_overrides(
    o: Option<&Der1547Overrides>,
    profile: GridCode,
    owner: &str,
) -> crate::Result<()> {
    let supplied = [
        ("fw_db_of_hz", o.and_then(|x| x.fw_db_of_hz).is_some()),
        ("fw_db_uf_hz", o.and_then(|x| x.fw_db_uf_hz).is_some()),
        ("fw_k_of", o.and_then(|x| x.fw_k_of).is_some()),
        ("fw_k_uf", o.and_then(|x| x.fw_k_uf).is_some()),
        ("fw_of_ref", o.and_then(|x| x.fw_of_ref).is_some()),
    ];
    let names: Vec<&str> = supplied
        .iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| *name)
        .collect();
    if names.is_empty() {
        Ok(())
    } else {
        Err(HaresError::Equipment(format!(
            "{owner}: der_1547 grid_code \"{}\" does not use the frequency-Watt \
             parameters; remove: {}",
            profile.as_str(),
            names.join(", ")
        )))
    }
}

/// Rejects stage-2 frequency overrides (`uf2_hz`, `uf2_s`, `of2_hz`, `of2_s`)
/// on a profile whose frequency protection is single-stage (AS/NZS 4777.2,
/// IEC 61727), so stage-1 overrides always govern both points and stage-2
/// parameters are never silently ignored or able to split the single stage.
fn reject_stage2_freq_overrides(
    o: Option<&Der1547Overrides>,
    profile: GridCode,
    owner: &str,
) -> crate::Result<()> {
    let supplied = [
        ("uf2_hz", o.and_then(|x| x.uf2_hz).is_some()),
        ("uf2_s", o.and_then(|x| x.uf2_s).is_some()),
        ("of2_hz", o.and_then(|x| x.of2_hz).is_some()),
        ("of2_s", o.and_then(|x| x.of2_s).is_some()),
    ];
    let names: Vec<&str> = supplied
        .iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| *name)
        .collect();
    if names.is_empty() {
        Ok(())
    } else {
        Err(HaresError::Equipment(format!(
            "{owner}: der_1547 grid_code \"{}\" has single-stage frequency protection \
             and does not accept stage-2 frequency overrides; use uf1_hz/uf1_s/of1_hz/of1_s \
             or grid_code = \"custom\"; remove: {}",
            profile.as_str(),
            names.join(", ")
        )))
    }
}

impl Der1547Tables {
    /// Every check on a resolved profile, run once at resolution.
    fn validate(&self, owner: &str) -> crate::Result<()> {
        let points: [(&str, f64, bool); 25] = [
            ("uv1_v", self.uv1.threshold, self.uv1.threshold > 0.0),
            ("uv1_s", self.uv1.clearing_s, self.uv1.clearing_s >= 0.0),
            ("uv2_v", self.uv2.threshold, self.uv2.threshold > 0.0),
            ("uv2_s", self.uv2.clearing_s, self.uv2.clearing_s >= 0.0),
            ("ov1_v", self.ov1.threshold, self.ov1.threshold > 0.0),
            ("ov1_s", self.ov1.clearing_s, self.ov1.clearing_s >= 0.0),
            ("ov2_v", self.ov2.threshold, self.ov2.threshold > 0.0),
            ("ov2_s", self.ov2.clearing_s, self.ov2.clearing_s >= 0.0),
            ("uf1_hz", self.uf1.threshold, self.uf1.threshold > 0.0),
            ("uf1_s", self.uf1.clearing_s, self.uf1.clearing_s >= 0.0),
            ("uf2_hz", self.uf2.threshold, self.uf2.threshold > 0.0),
            ("uf2_s", self.uf2.clearing_s, self.uf2.clearing_s >= 0.0),
            ("of1_hz", self.of1.threshold, self.of1.threshold > 0.0),
            ("of1_s", self.of1.clearing_s, self.of1.clearing_s >= 0.0),
            ("of2_hz", self.of2.threshold, self.of2.threshold > 0.0),
            ("of2_s", self.of2.clearing_s, self.of2.clearing_s >= 0.0),
            ("fw_db_of_hz", self.fw_db_of, self.fw_db_of >= 0.0),
            ("fw_db_uf_hz", self.fw_db_uf, self.fw_db_uf >= 0.0),
            ("fw_k_of", self.fw_k_of, self.fw_k_of > 0.0),
            ("fw_k_uf", self.fw_k_uf, self.fw_k_uf > 0.0),
            ("es_v_low_pu", self.es_v_low, self.es_v_low > 0.0),
            ("es_v_high_pu", self.es_v_high, self.es_v_high > 0.0),
            ("es_f_low_hz", self.es_f_low, self.es_f_low > 0.0),
            ("es_f_high_hz", self.es_f_high, self.es_f_high > 0.0),
            ("es_delay_s", self.es_delay_s, self.es_delay_s >= 0.0),
        ];
        for (name, value, ok) in points {
            if !(value.is_finite() && ok) {
                return Err(HaresError::Equipment(format!(
                    "{owner}: der_1547 override {name} = {value} is not a valid value"
                )));
            }
        }
        if self.es_v_low > self.es_v_high {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 override es_v_low_pu ({}) must not exceed \
                 es_v_high_pu ({})",
                self.es_v_low, self.es_v_high
            )));
        }
        if !(self.nominal_freq_hz.is_finite() && (40.0..=80.0).contains(&self.nominal_freq_hz)) {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 nominal_freq_hz {} is not a valid value in \
                 [40.0, 80.0] Hz",
                self.nominal_freq_hz
            )));
        }
        if self.es_f_low > self.es_f_high {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 override es_f_low_hz ({}) must not exceed \
                 es_f_high_hz ({})",
                self.es_f_low, self.es_f_high
            )));
        }
        // Cross-field ordering. The outer-stage inequalities are non-strict so
        // single-stage grid codes (uf2 == uf1, of1 == of2) are representable.
        if !(self.uf2.threshold <= self.uf1.threshold
            && self.uf1.threshold < self.nominal_freq_hz
            && self.nominal_freq_hz < self.of1.threshold
            && self.of1.threshold <= self.of2.threshold)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 frequency trip thresholds must satisfy \
                 uf2_hz ({}) <= uf1_hz ({}) < nominal_freq_hz ({}) < \
                 of1_hz ({}) <= of2_hz ({})",
                self.uf2.threshold,
                self.uf1.threshold,
                self.nominal_freq_hz,
                self.of1.threshold,
                self.of2.threshold
            )));
        }
        if self.uf1.threshold > self.nominal_freq_hz - self.fw_db_uf {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 under-frequency deadband must keep \
                 nominal_freq_hz ({}) - fw_db_uf_hz ({}) at or above \
                 uf1_hz ({})",
                self.nominal_freq_hz, self.fw_db_uf, self.uf1.threshold
            )));
        }
        if self.nominal_freq_hz + self.fw_db_of > self.of1.threshold {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 over-frequency deadband must keep \
                 nominal_freq_hz ({}) + fw_db_of_hz ({}) at or below \
                 of1_hz ({})",
                self.nominal_freq_hz, self.fw_db_of, self.of1.threshold
            )));
        }
        if !(self.uf1.threshold <= self.es_f_low
            && self.es_f_low < self.nominal_freq_hz
            && self.nominal_freq_hz < self.es_f_high
            && self.es_f_high <= self.of1.threshold)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 enter-service frequency window must satisfy \
                 uf1_hz ({}) <= es_f_low_hz ({}) < nominal_freq_hz ({}) < \
                 es_f_high_hz ({}) <= of1_hz ({})",
                self.uf1.threshold,
                self.es_f_low,
                self.nominal_freq_hz,
                self.es_f_high,
                self.of1.threshold
            )));
        }
        Ok(())
    }
}

/// The persisted per-DER 1547 run state (checkpoint payload).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Der1547State {
    /// Accumulated in-band seconds per trip point, capped at the point's
    /// clearing time.
    pub uv1_s: f64,
    pub uv2_s: f64,
    pub ov1_s: f64,
    pub ov2_s: f64,
    pub uf1_s: f64,
    pub uf2_s: f64,
    pub of1_s: f64,
    pub of2_s: f64,
    /// The trip latch: a tripped inverter produces nothing until the
    /// enter-service delay completes inside the enter-service windows.
    pub tripped: bool,
    pub trip_reason: u8,
    /// Accumulated in-window seconds toward the return to service.
    pub es_s: f64,
    /// The frequency-droop pre-disturbance output (pu of the active-power
    /// rating), latched on the step the deadband is crossed and held while
    /// the excursion holds.
    pub fw_p_pre_pu: Option<f64>,
    /// The most recent step's frequency-droop adjustment, in per unit of the rating.
    pub last_fw_adj_pu: f64,
}

impl Der1547State {
    /// The largest accumulated in-band time across the eight trip points,
    /// in seconds: how far into the closest clearing-time window the
    /// disturbance is. The state-based read for the steps the layer does
    /// not step (an idle export leg); a stepped step publishes its
    /// outcome, whose trip carries the firing point's own window.
    pub fn max_accumulator_s(&self) -> f64 {
        self.uv1_s
            .max(self.uv2_s)
            .max(self.ov1_s)
            .max(self.ov2_s)
            .max(self.uf1_s)
            .max(self.uf2_s)
            .max(self.of1_s)
            .max(self.of2_s)
    }
}

/// One step's grid-code outcome for one DER inverter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Der1547Outcome {
    /// True when the inverter is tripped for this step: cease to energize.
    pub tripped: bool,
    pub trip_reason: u8,
    /// The active-power reference, in W in injection space (positive =
    /// export): the injection the droop allows when online, 0 when
    /// tripped. Bitwise the model's own output when the droop's reference
    /// coincides with it in per unit, so a caller applies the reference on
    /// an exact comparison without disturbing the undrooped path.
    pub p_ref_w: f64,
    /// The frequency-droop adjustment applied this step [pu of rating]
    /// (reference minus pre-disturbance output; 0.0 when inactive).
    pub fw_adj_pu: f64,
    /// The accumulated time of the point the step's excursion is timed
    /// against, in seconds: on a trip, the firing point's own window (its
    /// clearing time, the maximum the standard grants) even when other
    /// bands ran on the step; while the inverter rides, the largest
    /// accumulated time across the eight points; zero while the latch
    /// holds.
    pub ride_through_s: f64,
    /// The enter-service accumulation, in seconds while tripped.
    pub enter_service_s: f64,
}

/// The per-DER grid-code controller: the resolved tables plus the run
/// state. Constructed at equipment init from the config's `der_1547`
/// block; its state rides the equipment's checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct Der1547Controller {
    tables: Der1547Tables,
    p_max_w: f64,
    state: Der1547State,
    /// Whether the selected profile and technology define a charge-leg
    /// frequency response. Resolved once with the tables, never per step.
    governs_charge: bool,
}

impl Der1547Controller {
    /// Builds a controller from a settings block, the DER technology the
    /// profile governs, and the inverter's active-power rating, in W at
    /// unity power factor (the droop's per-unit base). The rating must be
    /// positive. `service_nominal_freq_hz` is the declared nominal service
    /// frequency the dwelling is connected to
    /// (`env.grid.nominal_frequency_hz`): the profile's own `nominal_freq_hz`
    /// must match it, so a 60 Hz profile cannot be attached to a 50 Hz
    /// service.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when the tables fail validation, the rating is
    /// not a positive finite value, or the profile's nominal frequency does
    /// not match the service's.
    pub fn new(
        settings: &Der1547Settings,
        technology: Der1547Technology,
        p_max_w: f64,
        owner: &str,
        service_nominal_freq_hz: f64,
    ) -> crate::Result<Self> {
        if !p_max_w.is_finite() || p_max_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 requires a positive active-power rating, \
                 got {p_max_w} W"
            )));
        }
        let tables = settings.resolve_tables_for(technology, owner)?;
        if !(service_nominal_freq_hz.is_finite()
            && (tables.nominal_freq_hz - service_nominal_freq_hz).abs() <= 1e-6)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 profile nominal_freq_hz {} does not match \
                 the grid service simulation.grid.frequency_hz \
                 {service_nominal_freq_hz}",
                tables.nominal_freq_hz
            )));
        }
        let governs_charge = technology == Der1547Technology::EnergyStorage
            && matches!(
                settings.grid_code,
                Some(GridCode::En50549_1 | GridCode::AsNzs4777_2RegionA | GridCode::Custom)
            );
        Ok(Self {
            tables,
            p_max_w,
            state: Der1547State::default(),
            governs_charge,
        })
    }

    /// The resolved tables (defaults with the operator's overrides).
    pub fn tables(&self) -> &Der1547Tables {
        &self.tables
    }

    pub fn state(&self) -> &Der1547State {
        &self.state
    }

    /// Restores checkpointed state.
    pub fn restore_state(&mut self, state: Der1547State) {
        self.state = state;
    }

    /// Records a step in which the DER function did not conduct (the
    /// caller's inverter was off): the frequency-droop pre-disturbance
    /// latch clears, so an excursion that ended while the inverter was
    /// idle cannot anchor the next one. The trip latch and the
    /// enter-service accumulation are the export leg's own state and are
    /// untouched.
    pub fn note_inactive_step(&mut self) {
        self.state.fw_p_pre_pu = None;
        self.state.last_fw_adj_pu = 0.0;
    }

    /// The frequency-droop (frequency-Watt) reference for an online step, in
    /// per unit of the active-power rating, plus the adjustment applied
    /// (reference minus pre-disturbance output). No adjustment inside the
    /// profile's continuous-operation band; beyond it the profile's response
    /// curve applies from the pre-disturbance output. The Generic profiles
    /// ramp at 1/(nominal x k) pu per Hz (EPRI OpenDER Eq. 3.7.1-13/14); the
    /// AS/NZS profiles follow the standard's own curve; IEC 61727 disables
    /// the function. Over-frequency ramps down toward the injection floor;
    /// under-frequency ramps up toward the available injection.
    ///
    /// The reference stays inside the deliverable window: the floor below,
    /// the available injection above. The anchor is the crossing step's
    /// operating point; a capability that tightened since the crossing (a
    /// falling irradiance, a deepening demand-response shed) governs the
    /// reference the same way it governs the model's own output. The up-ramp
    /// composes only the availability cap (a charging pack's under-frequency
    /// ask is already above its floor), the down-ramp both.
    fn droop_reference_pu(
        &mut self,
        p_normal_pu: f64,
        p_avail_pu: f64,
        p_floor_pu: f64,
        f_hz: f64,
    ) -> (f64, f64) {
        let response = self.tables.frequency_response;
        let (over, under) = match response {
            FrequencyResponseKind::Disabled => (false, false),
            FrequencyResponseKind::Generic => (
                f_hz > self.tables.nominal_freq_hz + self.tables.fw_db_of,
                f_hz < self.tables.nominal_freq_hz - self.tables.fw_db_uf,
            ),
            FrequencyResponseKind::AsNzsGeneration | FrequencyResponseKind::AsNzsStorage => {
                (f_hz > ASNZS4777_2_F_ULCO_HZ, f_hz < ASNZS4777_2_F_LLCO_HZ)
            }
        };
        let (p_ref_pu, fw_adj_pu) = if !over && !under {
            self.state.fw_p_pre_pu = None;
            (p_normal_pu, 0.0)
        } else {
            let p_pre = match self.state.fw_p_pre_pu {
                Some(p) => p,
                None => {
                    // Engage step: latch the pre-disturbance output
                    // (Eq. 3.7.1-12), which is the model's undrooped output
                    // this step: the operating point the disturbance found.
                    // It is held for the excursion, so the ramp does not
                    // ratchet down with its own curtailment.
                    self.state.fw_p_pre_pu = Some(p_normal_pu);
                    p_normal_pu
                }
            };
            let raw = match response {
                // Unreachable: `Disabled` sets neither `over` nor `under`,
                // so this branch returned above.
                FrequencyResponseKind::Disabled => p_pre,
                FrequencyResponseKind::Generic => {
                    generic_response(&self.tables, p_pre, f_hz, under)
                }
                FrequencyResponseKind::AsNzsGeneration => {
                    as_nzs_generation_response(p_pre, f_hz, under)
                }
                FrequencyResponseKind::AsNzsStorage => {
                    as_nzs_storage_response(p_pre, p_floor_pu, f_hz, under)
                }
            };
            let p_ref = if under {
                raw.min(p_avail_pu)
            } else {
                raw.max(p_floor_pu).min(p_avail_pu)
            };
            (p_ref, p_ref - p_pre)
        };
        self.state.last_fw_adj_pu = fw_adj_pu;
        (p_ref_pu, fw_adj_pu)
    }

    /// True when the resolved profile's frequency response governs the charge
    /// leg as well as the export leg. EN 50549-1 and custom storage use the
    /// Generic equations on both legs, and AS/NZS 4777.2 storage defines its
    /// own charge curtailment and ramp. Legacy and named IEEE profiles retain
    /// their export-only charge-leg parity; non-synchronous generation and
    /// disabled IEC 61727 response never govern charging.
    pub fn governs_charge(&self) -> bool {
        self.governs_charge
    }

    /// The frequency-droop reference for a charge leg, in W in injection
    /// space (negative = charge). The charge leg never runs the trip state
    /// machine (the trip tables are the export function's) and never
    /// exports; a profile that governs the charge side (`governs_charge`)
    /// adjusts the charging power here, and every other profile returns
    /// `p_normal_w` bitwise with the pre-disturbance latch cleared, exactly
    /// as an inactive step does. `p_normal_w` is the model's own charge this
    /// step (negative), `p_floor_w` the negative charge bound. Advances the
    /// same pre-disturbance latch `step` uses, so a leg change inside an
    /// excursion does not re-anchor. `utility_up` false on a utility-outage
    /// step resets the latch: the grid-support response does not run off a
    /// dead grid.
    pub fn droop_charge_reference_w(
        &mut self,
        f_hz: f64,
        utility_up: bool,
        p_normal_w: f64,
        p_floor_w: f64,
    ) -> f64 {
        if !utility_up || !self.governs_charge() {
            self.note_inactive_step();
            return p_normal_w;
        }
        let p_max = self.p_max_w;
        let p_normal_pu = p_normal_w / p_max;
        // The charge leg never exports, so the availability is zero: an
        // under-frequency generation-style ask caps at no injection rather
        // than flipping the charge leg into export (the export leg is
        // separately commanded).
        let (p_ref_pu, _) = self.droop_reference_pu(p_normal_pu, 0.0, p_floor_w / p_max, f_hz);
        if p_ref_pu == p_normal_pu {
            p_normal_w
        } else {
            p_ref_pu * p_max
        }
    }

    /// True when the bus voltage or the grid frequency sits in a band the
    /// trip tables govern under the service's grid code: the continuous
    /// operation watch band, under the category-III UV1 0.88 pu / shared
    /// OV1 1.10 pu and the 60 Hz `[58.5, 61.2] Hz` trip bounds on a 60 Hz
    /// service, or the EN 50549-1 / IEC 61727 band `[0.85, 1.10] pu` and
    /// `[49.0, 51.0] Hz` on a 50 Hz service. The unconfigured layer's
    /// excursion detector uses it. This is the unconfigured watch band, not
    /// a configured grid-code profile: a DER with a `der_1547` block uses
    /// its own resolved tables.
    pub fn excursion_present(v_pu: f64, f_hz: f64, nominal_freq_hz: f64) -> bool {
        let (uv_watch, uf_watch, of_watch) =
            if (nominal_freq_hz - GRID_CODE_50HZ_NOMINAL_FREQ_HZ).abs() <= 1e-6 {
                (
                    GRID_CODE_50HZ_UV_WATCH_PU,
                    GRID_CODE_50HZ_UF_WATCH_HZ,
                    GRID_CODE_50HZ_OF_WATCH_HZ,
                )
            } else {
                (
                    IEEE1547_CAT3_UV1_TRIP_V_PU,
                    IEEE1547_UF1_TRIP_F_HZ,
                    IEEE1547_OF1_TRIP_F_HZ,
                )
            };
        v_pu < uv_watch || v_pu > IEEE1547_OV1_TRIP_V_PU || f_hz < uf_watch || f_hz > of_watch
    }

    /// Steps the controller. `v_pu` is the voltage the inverter's
    /// terminals see (the bus voltage); `f_hz` the grid frequency;
    /// `utility_up` false on a utility-outage step (the outage model's
    /// contract governs instead: the trip timers and the frequency-droop
    /// latch reset, a latched trip waits on the enter-service windows,
    /// which an islanded bus can satisfy). `p_normal_w` is the model's own
    /// output this step in injection space (positive = export, negative =
    /// import for a bidirectional inverter); `p_avail_w` the maximum
    /// injection the DER can deliver this step; `p_floor_w` the minimum
    /// injection the droop may drive toward (0 for a generation-only
    /// inverter, the negative charge limit for a battery). The droop's
    /// reference composes as the floor-bounded ask capped at the available
    /// injection, in both ramp directions: the up-ramp rises from the
    /// anchor but never past the availability, and the down-ramp floors at
    /// the injection floor and then caps at the availability, so a
    /// capability that tightened inside a held excursion governs the
    /// reference the same way it governs the model's own output. The cap
    /// composes last, so an availability below the floor (a contradictory
    /// pair: the DER cannot reach the floor's injection) leaves the
    /// reference at the availability rather than at an unreachable floor.
    ///
    /// A non-finite bus voltage or frequency trips an untripped layer
    /// with the input-invalid reason code, and the trip latches like the
    /// standard ones (matching `GridState::bus_energized`'s NaN
    /// robustness: a poisoned grid state de-energizes the inverter rather
    /// than un-gating it); the return to service waits on the
    /// enter-service windows, and an already-tripped controller's latch
    /// carries through the step unchanged. A non-positive or non-finite
    /// timestep is an error.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when `dt_s` is not a positive finite
    /// number of seconds.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        v_pu: f64,
        f_hz: f64,
        dt_s: f64,
        utility_up: bool,
        p_normal_w: f64,
        p_avail_w: f64,
        p_floor_w: f64,
    ) -> crate::Result<Der1547Outcome> {
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "der_1547: the timestep must be a positive number of \
                 seconds, got {dt_s}"
            )));
        }
        if !v_pu.is_finite() || !f_hz.is_finite() {
            // A poisoned grid reading de-energizes the step: NaN fails
            // every band comparison (each comparison against a NaN is
            // false), so the layer cannot evaluate any condition. On an
            // untripped controller the reading is a fail-safe TRIP: it
            // carries its own reason code (the vocabulary's word for the
            // condition no table names) and LATCHES like the standard
            // trips, the enter-service procedure guarding the return to
            // service exactly as for any fired condition; resuming
            // without it would re-energize into a grid the reading could
            // not evaluate, and a poison mid-ride-through is the same
            // cannot-evaluate state a dead bus is. On an already-tripped
            // controller the latch holds and the poison changes nothing:
            // the step carries no evidence, so the fired condition's
            // record and the return-to-service wait are untouched (the
            // poison step publishes the latched arm's own outcome shape).
            if !self.state.tripped {
                self.state.tripped = true;
                self.state.trip_reason = trip_reason::INPUT_INVALID;
                self.state.es_s = 0.0;
                self.state.uv1_s = 0.0;
                self.state.uv2_s = 0.0;
                self.state.ov1_s = 0.0;
                self.state.ov2_s = 0.0;
                self.state.uf1_s = 0.0;
                self.state.uf2_s = 0.0;
                self.state.of1_s = 0.0;
                self.state.of2_s = 0.0;
                self.state.fw_p_pre_pu = None;
                self.state.last_fw_adj_pu = 0.0;
            }
            return Ok(Der1547Outcome {
                tripped: true,
                trip_reason: self.state.trip_reason,
                p_ref_w: 0.0,
                fw_adj_pu: 0.0,
                ride_through_s: 0.0,
                enter_service_s: self.state.es_s,
            });
        }
        let p_max = self.p_max_w;
        let p_normal_pu = p_normal_w / p_max;
        let p_avail_pu = p_avail_w / p_max;
        let p_floor_pu = p_floor_w / p_max;

        if self.state.tripped {
            // Return to service: accumulate inside the enter-service
            // windows, reset outside them, re-energize on the first
            // in-window step whose accumulated time reaches the delay.
            // The delay is a minimum, so the windows gate it even at
            // zero: a zero-length wait still needs an in-window step. The
            // re-energized step produces the model's own output from that
            // step on.
            let in_window = v_pu >= self.tables.es_v_low
                && v_pu <= self.tables.es_v_high
                && f_hz >= self.tables.es_f_low
                && f_hz <= self.tables.es_f_high;
            if in_window {
                self.state.es_s = (self.tables.es_delay_s).min(self.state.es_s + dt_s);
            } else {
                self.state.es_s = 0.0;
            }
            let reconnected = in_window && self.state.es_s >= self.tables.es_delay_s;
            if reconnected {
                self.state.tripped = false;
                self.state.trip_reason = trip_reason::NONE;
                self.state.es_s = 0.0;
                self.state.fw_p_pre_pu = None;
                self.state.last_fw_adj_pu = 0.0;
                Ok(Der1547Outcome {
                    tripped: false,
                    trip_reason: trip_reason::NONE,
                    p_ref_w: p_normal_w,
                    fw_adj_pu: 0.0,
                    ride_through_s: 0.0,
                    enter_service_s: 0.0,
                })
            } else {
                Ok(Der1547Outcome {
                    tripped: true,
                    trip_reason: self.state.trip_reason,
                    p_ref_w: 0.0,
                    fw_adj_pu: 0.0,
                    ride_through_s: 0.0,
                    enter_service_s: self.state.es_s,
                })
            }
        } else if !utility_up {
            // Utility outage with the inverter still online: the outage
            // model's contract governs (the dead-bus gate zeroes a
            // grid-following inverter; an islanded bus is the island
            // source's physics). The trip timers and the droop latch reset;
            // the caller's outage gate handles the power.
            self.state.uv1_s = 0.0;
            self.state.uv2_s = 0.0;
            self.state.ov1_s = 0.0;
            self.state.ov2_s = 0.0;
            self.state.uf1_s = 0.0;
            self.state.uf2_s = 0.0;
            self.state.of1_s = 0.0;
            self.state.of2_s = 0.0;
            self.state.fw_p_pre_pu = None;
            self.state.last_fw_adj_pu = 0.0;
            Ok(Der1547Outcome {
                tripped: false,
                trip_reason: trip_reason::NONE,
                p_ref_w: p_normal_w,
                fw_adj_pu: 0.0,
                ride_through_s: 0.0,
                enter_service_s: 0.0,
            })
        } else {
            // Grid-connected online: integrate every trip point's on-delay.
            // The points are visited deepest-first; the first firing point
            // in that order names the reason. A voltage point precedes a
            // frequency point when a simultaneous excursion completes both
            // bands on one step: every point integrates independently, and
            // the reason is the first fired in this fixed order rather than
            // a resolution between classes (the standard defines each point
            // against its own disturbance; it does not rank them).
            let dt = dt_s;
            let mut max_acc = 0.0_f64;
            // The reason and the window its own timer reached. Both ride
            // the trip: another holding band's accumulator is not evidence
            // about the point that fired.
            let mut fired: Option<(u8, f64)> = None;
            macro_rules! accumulate {
                ($field:ident, $cond:expr, $point:expr, $reason:expr) => {{
                    let point: &TripPoint = &$point;
                    let holds = $cond;
                    if holds {
                        self.state.$field = point.clearing_s.min(self.state.$field + dt);
                    } else {
                        self.state.$field = 0.0;
                    }
                    max_acc = max_acc.max(self.state.$field);
                    // A point fires only on a step its condition holds:
                    // the accumulator of a band the bus is not in is zero,
                    // and a zero clearing time must not turn that zero
                    // into a trip.
                    if holds && self.state.$field >= point.clearing_s && fired.is_none() {
                        fired = Some(($reason, self.state.$field));
                    }
                }};
            }
            accumulate!(
                uv2_s,
                v_pu < self.tables.uv2.threshold,
                self.tables.uv2,
                trip_reason::UV2
            );
            accumulate!(
                uv1_s,
                v_pu < self.tables.uv1.threshold,
                self.tables.uv1,
                trip_reason::UV1
            );
            accumulate!(
                ov2_s,
                v_pu > self.tables.ov2.threshold,
                self.tables.ov2,
                trip_reason::OV2
            );
            accumulate!(
                ov1_s,
                v_pu > self.tables.ov1.threshold,
                self.tables.ov1,
                trip_reason::OV1
            );
            accumulate!(
                uf2_s,
                f_hz < self.tables.uf2.threshold,
                self.tables.uf2,
                trip_reason::UF2
            );
            accumulate!(
                uf1_s,
                f_hz < self.tables.uf1.threshold,
                self.tables.uf1,
                trip_reason::UF1
            );
            accumulate!(
                of2_s,
                f_hz > self.tables.of2.threshold,
                self.tables.of2,
                trip_reason::OF2
            );
            accumulate!(
                of1_s,
                f_hz > self.tables.of1.threshold,
                self.tables.of1,
                trip_reason::OF1
            );

            if let Some((reason, window_reached_s)) = fired {
                // A single-stage profile (uf2 == uf1, of1 == of2, and the
                // same for the voltage pair) is one protection stage: the
                // deeper point's reason is reported under its stage-1 label
                // while the numeric code stays the shallower point's.
                let reason = match reason {
                    trip_reason::UV2 if self.tables.uv2 == self.tables.uv1 => trip_reason::UV1,
                    trip_reason::OV2 if self.tables.ov2 == self.tables.ov1 => trip_reason::OV1,
                    trip_reason::UF2 if self.tables.uf2 == self.tables.uf1 => trip_reason::UF1,
                    trip_reason::OF2 if self.tables.of2 == self.tables.of1 => trip_reason::OF1,
                    other => other,
                };
                self.state.tripped = true;
                self.state.trip_reason = reason;
                self.state.es_s = 0.0;
                self.state.uv1_s = 0.0;
                self.state.uv2_s = 0.0;
                self.state.ov1_s = 0.0;
                self.state.ov2_s = 0.0;
                self.state.uf1_s = 0.0;
                self.state.uf2_s = 0.0;
                self.state.of1_s = 0.0;
                self.state.of2_s = 0.0;
                self.state.fw_p_pre_pu = None;
                self.state.last_fw_adj_pu = 0.0;
                Ok(Der1547Outcome {
                    tripped: true,
                    trip_reason: reason,
                    p_ref_w: 0.0,
                    fw_adj_pu: 0.0,
                    ride_through_s: window_reached_s,
                    enter_service_s: 0.0,
                })
            } else {
                let (p_ref_pu, fw_adj_pu) =
                    self.droop_reference_pu(p_normal_pu, p_avail_pu, p_floor_pu, f_hz);
                // When the reference coincides with the model's own output
                // in per unit (the droop is inactive, or its cap binds at
                // the model's output), the outcome carries the model's
                // value bitwise rather than its pu round-trip: the callers
                // apply the reference on an exact comparison, so the
                // nominal-frequency path stays bit-identical.
                let p_ref_w = if p_ref_pu == p_normal_pu {
                    p_normal_w
                } else {
                    p_ref_pu * p_max
                };
                Ok(Der1547Outcome {
                    tripped: false,
                    trip_reason: trip_reason::NONE,
                    p_ref_w,
                    fw_adj_pu,
                    ride_through_s: max_acc,
                    enter_service_s: 0.0,
                })
            }
        }
    }
}

/// The Generic frequency-Watt curve (IEEE 1547 / EN 50549-1): a linear ramp
/// from the pre-disturbance output at `1/(nominal x k)` pu per Hz beyond the
/// deadband. The over-frequency ramp scales by `fw_of_ref` (`RatedPower`
/// scales the full per-unit delta, `FrozenPower` by the latched operating
/// point); the under-frequency ramp adds the full delta.
fn generic_response(tables: &Der1547Tables, p_pre: f64, f_hz: f64, under: bool) -> f64 {
    if under {
        let delta = (tables.nominal_freq_hz - tables.fw_db_uf - f_hz)
            / (tables.nominal_freq_hz * tables.fw_k_uf);
        p_pre + delta
    } else {
        let ref_pu = match tables.fw_of_ref {
            DroopPowerReference::RatedPower => 1.0,
            DroopPowerReference::FrozenPower => p_pre.max(0.0),
        };
        let delta = (f_hz - tables.nominal_freq_hz - tables.fw_db_of)
            / (tables.nominal_freq_hz * tables.fw_k_of);
        p_pre - delta * ref_pu
    }
}

/// The AS/NZS 4777.2 generation curve (clause 4.5.3.2/4.5.3.3): the
/// under-frequency ramp interpolates the pre-disturbance output toward
/// `P_max` at `f_Pmax`, the over-frequency ramp scales it toward zero at
/// `f_Pmin`.
fn as_nzs_generation_response(p_pre: f64, f_hz: f64, under: bool) -> f64 {
    if under {
        let frac = ((ASNZS4777_2_F_LLCO_HZ - f_hz)
            / (ASNZS4777_2_F_LLCO_HZ - ASNZS4777_2_F_PMAX_HZ))
            .clamp(0.0, 1.0);
        p_pre + (1.0 - p_pre) * frac
    } else {
        let frac = ((ASNZS4777_2_F_PMIN_HZ - f_hz)
            / (ASNZS4777_2_F_PMIN_HZ - ASNZS4777_2_F_ULCO_HZ))
            .clamp(0.0, 1.0);
        p_pre.max(0.0) * frac
    }
}

/// The AS/NZS 4777.2 energy-storage curve: under-frequency discharges ramp
/// up like generation while charging ramps are curtailed to zero at
/// `f_stop-ch`; over-frequency discharges are curtailed to zero at
/// `f_transition` and the charging ramp then climbs to the configured charge
/// floor `p_floor` at `f_Pmin`. A pack already charging preserves its charge
/// rate through the discharge-curtailment stage, and the stage-2 ramp starts
/// from that preserved rate so the curve is continuous at the transition.
fn as_nzs_storage_response(p_pre: f64, p_floor: f64, f_hz: f64, under: bool) -> f64 {
    if under {
        if p_pre >= 0.0 {
            as_nzs_generation_response(p_pre, f_hz, true)
        } else {
            let frac = ((f_hz - ASNZS4777_2_F_STOP_CH_HZ)
                / (ASNZS4777_2_F_LLCO_HZ - ASNZS4777_2_F_STOP_CH_HZ))
                .clamp(0.0, 1.0);
            p_pre * frac
        }
    } else if f_hz <= ASNZS4777_2_F_TRANSITION_HZ {
        if p_pre >= 0.0 {
            let frac = ((ASNZS4777_2_F_TRANSITION_HZ - f_hz)
                / (ASNZS4777_2_F_TRANSITION_HZ - ASNZS4777_2_F_ULCO_HZ))
                .clamp(0.0, 1.0);
            p_pre * frac
        } else {
            p_pre
        }
    } else {
        let base = if p_pre >= 0.0 { 0.0 } else { p_pre };
        let frac = ((f_hz - ASNZS4777_2_F_TRANSITION_HZ)
            / (ASNZS4777_2_F_PMIN_HZ - ASNZS4777_2_F_TRANSITION_HZ))
            .clamp(0.0, 1.0);
        base + (p_floor - base) * frac
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "TestDER";

    fn cat2() -> Der1547Settings {
        Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: None,
        }
    }

    /// The operator surface of a 50 Hz service: a non-60 Hz nominal plus
    /// every frequency override it requires. The voltage and time fields
    /// keep their Category II defaults.
    fn fifty_hz_overrides() -> Der1547Overrides {
        Der1547Overrides {
            nominal_freq_hz: Some(50.0),
            uf2_hz: Some(46.5),
            uf1_hz: Some(48.5),
            of1_hz: Some(51.2),
            of2_hz: Some(52.0),
            es_f_low_hz: Some(49.5),
            es_f_high_hz: Some(50.1),
            ..Default::default()
        }
    }

    fn fifty_hz_settings() -> Der1547Settings {
        Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(fifty_hz_overrides()),
        }
    }

    fn controller(settings: &Der1547Settings, p_max_w: f64) -> Der1547Controller {
        Der1547Controller::new(
            settings,
            Der1547Technology::NonSynchronous,
            p_max_w,
            OWNER,
            IEEE1547_NOMINAL_FREQ_HZ,
        )
        .expect("valid controller")
    }

    /// One grid-connected step at the given voltage and frequency for a
    /// DER whose model output and availability are both `p_w`.
    fn one_step(
        ctrl: &mut Der1547Controller,
        v_pu: f64,
        f_hz: f64,
        dt_s: f64,
        p_w: f64,
    ) -> Der1547Outcome {
        ctrl.step(v_pu, f_hz, dt_s, true, p_w, p_w, 0.0)
            .expect("valid step")
    }

    // -- The table pins: the Category II defaults (IEEE 1547-2018 voltage
    //    shall-trip Tables 11-13 via NERC Table 1.2 / MISO Table 3; the
    //    frequency trip, droop and enter-service defaults via MISO Tables
    //    6, 8 and 9). --

    #[test]
    fn category_ii_defaults_match_the_standard() {
        let t = *controller(&cat2(), 5000.0).tables();
        // Voltage shall-trip defaults, Category II.
        assert_eq!(t.uv1.threshold, 0.70);
        assert_eq!(t.uv1.clearing_s, 10.0);
        assert_eq!(t.uv2.threshold, 0.45);
        assert_eq!(t.uv2.clearing_s, 0.16);
        assert_eq!(t.ov1.threshold, 1.10);
        assert_eq!(t.ov1.clearing_s, 2.0);
        assert_eq!(t.ov2.threshold, 1.20);
        assert_eq!(t.ov2.clearing_s, 0.16);
        // Frequency shall-trip defaults (identical across categories).
        assert_eq!(t.uf1.threshold, 58.5);
        assert_eq!(t.uf1.clearing_s, 300.0);
        assert_eq!(t.uf2.threshold, 56.5);
        assert_eq!(t.uf2.clearing_s, 0.16);
        assert_eq!(t.of1.threshold, 61.2);
        assert_eq!(t.of1.clearing_s, 300.0);
        assert_eq!(t.of2.threshold, 62.0);
        assert_eq!(t.of2.clearing_s, 0.16);
        // Frequency-droop defaults.
        assert_eq!(t.fw_db_of, 0.036);
        assert_eq!(t.fw_db_uf, 0.036);
        assert_eq!(t.fw_k_of, 0.05);
        assert_eq!(t.fw_k_uf, 0.05);
        // Enter-service defaults.
        assert_eq!(t.es_v_low, 0.917);
        assert_eq!(t.es_v_high, 1.05);
        assert_eq!(t.es_f_low, 59.5);
        assert_eq!(t.es_f_high, 60.1);
        assert_eq!(t.es_delay_s, 300.0);
    }

    #[test]
    fn category_i_and_iii_defaults_match_the_standard() {
        let cat1 = Der1547Settings {
            category: Some(Der1547Category::CatI),
            grid_code: None,
            overrides: None,
        };
        let t1 = *controller(&cat1, 5000.0).tables();
        assert_eq!(t1.uv1.threshold, 0.70);
        assert_eq!(t1.uv1.clearing_s, 2.0);
        assert_eq!(t1.uv2.threshold, 0.45);
        assert_eq!(t1.uv2.clearing_s, 0.16);
        assert_eq!(t1.ov1.clearing_s, 2.0);

        let cat3 = Der1547Settings {
            category: Some(Der1547Category::CatIII),
            grid_code: None,
            overrides: None,
        };
        let t3 = *controller(&cat3, 5000.0).tables();
        assert_eq!(t3.uv1.threshold, 0.88);
        assert_eq!(t3.uv1.clearing_s, 21.0);
        assert_eq!(t3.uv2.threshold, 0.50);
        assert_eq!(t3.uv2.clearing_s, 2.0);
        assert_eq!(t3.ov1.clearing_s, 13.0);
        // Frequency, droop and enter-service are category-invariant.
        assert_eq!(t3.uf1.threshold, 58.5);
        assert_eq!(t3.of2.threshold, 62.0);
        assert_eq!(t3.es_delay_s, 300.0);
    }

    #[test]
    fn overrides_apply_and_are_validated() {
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                uv1_s: Some(21.0),
                es_delay_s: Some(60.0),
                ..Default::default()
            }),
        };
        let t = *controller(&settings, 5000.0).tables();
        assert_eq!(t.uv1.clearing_s, 21.0);
        assert_eq!(t.uv1.threshold, 0.70, "an unset override takes the default");
        assert_eq!(t.es_delay_s, 60.0);

        for bad in [
            Der1547Overrides {
                uv1_v: Some(-1.0),
                ..Default::default()
            },
            Der1547Overrides {
                uv1_s: Some(f64::NAN),
                ..Default::default()
            },
            Der1547Overrides {
                fw_k_of: Some(0.0),
                ..Default::default()
            },
            Der1547Overrides {
                es_delay_s: Some(-5.0),
                ..Default::default()
            },
            Der1547Overrides {
                es_v_low_pu: Some(1.10),
                es_v_high_pu: Some(1.05),
                ..Default::default()
            },
        ] {
            let settings = Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: Some(bad),
            };
            let err = Der1547Controller::new(
                &settings,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                IEEE1547_NOMINAL_FREQ_HZ,
            )
            .expect_err("an invalid override is a configuration error");
            assert!(err.to_string().contains("der_1547"), "{err}");
        }

        let err = Der1547Controller::new(
            &cat2(),
            Der1547Technology::NonSynchronous,
            -1.0,
            OWNER,
            IEEE1547_NOMINAL_FREQ_HZ,
        )
        .expect_err("a nonpositive rating is a configuration error");
        assert!(err.to_string().contains("active-power rating"), "{err}");
    }

    /// The timestep's contract: the layer integrates a positive finite
    /// number of seconds. A zero or negative step would freeze or rewind
    /// every timer, and a non-finite one would leave the accumulators
    /// meaningless, so both are refused with an error naming the
    /// timestep.
    #[test]
    fn a_non_positive_or_non_finite_timestep_is_refused() {
        let mut ctrl = controller(&cat2(), 5000.0);
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let err = ctrl
                .step(0.6, 60.0, bad, true, 2700.0, 2700.0, 0.0)
                .expect_err("a non-positive or non-finite timestep is refused");
            assert!(err.to_string().contains("timestep"), "{err}");
        }
    }

    // -- The trip and ride-through witnesses. --

    /// The brownout round's F8 defect witness: a sustained 0.6 pu sag sits
    /// in UV1's band (0.45 <= V < 0.70); the Category II default clearing
    /// time is 10 s, so a timestep that reaches it is a tripped step. The
    /// pre-1547 model left the inverter at full output through the sag.
    #[test]
    fn sustained_06pu_sag_trips_a_category_ii_inverter() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 0.6, 60.0, 900.0, 2700.0);
        assert!(out.tripped, "the 0.6 pu sag must trip the inverter");
        assert_eq!(out.trip_reason, trip_reason::UV1);
        assert_eq!(out.p_ref_w, 0.0);
        assert_eq!(
            out.ride_through_s, 10.0,
            "the accumulator caps at the window"
        );
    }

    /// The ride-through window honored: at a timestep finer than the
    /// clearing time the inverter keeps producing until the accumulated
    /// in-band time reaches the window, and the window's boundary is the
    /// trip.
    #[test]
    fn ride_through_window_holds_until_the_boundary_step() {
        let mut ctrl = controller(&cat2(), 5000.0);
        // 5 s steps: two steps accumulate 10 s; the second is the trip.
        let ride = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(!ride.tripped, "5 s inside a 10 s window rides through");
        assert_eq!(ride.p_ref_w, 2700.0);
        assert_eq!(ride.ride_through_s, 5.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(
            trip.tripped,
            "the accumulated 10 s reaches the window: trip"
        );
        assert_eq!(trip.trip_reason, trip_reason::UV1);

        // The voltage boundary: exactly 0.70 pu is not inside UV1's band
        // (the condition is strict), so no trip however long it holds.
        let mut ctrl = controller(&cat2(), 5000.0);
        let at_boundary = one_step(&mut ctrl, 0.70, 60.0, 900.0, 2700.0);
        assert!(!at_boundary.tripped, "0.70 pu is not below UV1's 0.70");
        let below = one_step(&mut ctrl, 0.6999, 60.0, 900.0, 2700.0);
        assert!(below.tripped, "0.6999 pu is below UV1's 0.70");

        // The deep-sag window: 0.4 pu trips on UV2's 0.16 s, not UV1's.
        let mut ctrl = controller(&cat2(), 5000.0);
        let deep = one_step(&mut ctrl, 0.4, 60.0, 5.0, 2700.0);
        assert!(deep.tripped, "0.4 pu is below UV2's 0.45");
        assert_eq!(deep.trip_reason, trip_reason::UV2);
    }

    #[test]
    fn overvoltage_and_frequency_points_trip_per_their_windows() {
        // 1.25 pu is beyond OV2's 1.20: 0.16 s clears on any timestep.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.25, 60.0, 900.0, 0.0);
        assert!(out.tripped);
        assert_eq!(out.trip_reason, trip_reason::OV2);

        // 1.15 pu is inside OV1's band (1.10 < V <= 1.20): a 900 s step
        // clears OV1's 2.0 s window.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.15, 60.0, 900.0, 0.0);
        assert!(out.tripped);
        assert_eq!(out.trip_reason, trip_reason::OV1);

        // 62.5 Hz is beyond OF2's 62.0; 58.0 Hz sits in UF1's band
        // (56.5 <= f < 58.5); 56.0 Hz is beyond UF2's 56.5.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.0, 62.5, 900.0, 2700.0);
        assert!(out.tripped);
        assert_eq!(out.trip_reason, trip_reason::OF2);

        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.0, 58.0, 900.0, 2700.0);
        assert!(out.tripped, "900 s clears UF1's 300 s window");
        assert_eq!(out.trip_reason, trip_reason::UF1);

        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.0, 56.0, 900.0, 2700.0);
        assert!(out.tripped);
        assert_eq!(out.trip_reason, trip_reason::UF2);

        // 61.5 Hz is inside OF1's band: a fine timestep rides; the window
        // completes on the step that reaches 300 s (the fifth 60 s step).
        let mut ctrl = controller(&cat2(), 5000.0);
        let ride = one_step(&mut ctrl, 1.0, 61.5, 60.0, 2700.0);
        assert!(!ride.tripped);
        for step in 2..=4 {
            let out = one_step(&mut ctrl, 1.0, 61.5, 60.0, 2700.0);
            assert!(!out.tripped, "step {step}: 60 x {step} s is below 300 s");
        }
        let out = one_step(&mut ctrl, 1.0, 61.5, 60.0, 2700.0);
        assert!(out.tripped, "300 s accumulated at the fifth 60 s step");
        assert_eq!(out.trip_reason, trip_reason::OF1);
    }

    /// A zero clearing time is "trip on the step the condition holds". The
    /// accumulator of a point whose condition is false is zero, and a
    /// zero-length window is not itself a trip: a point must never fire on
    /// a condition it does not see, whatever its clearing time (the
    /// operator's surface admits 0.0 as a clearing time).
    #[test]
    fn zero_clearing_time_trips_only_while_its_condition_holds() {
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                uv1_s: Some(0.0),
                ..Default::default()
            }),
        };
        let mut ctrl = controller(&settings, 5000.0);
        let nominal = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        assert!(
            !nominal.tripped,
            "1.0 pu is inside no under-voltage band: the zero window never starts"
        );
        assert_eq!(nominal.p_ref_w, 4500.0, "the inverter rides at full output");

        let sag = one_step(&mut ctrl, 0.6, 60.0, 900.0, 4500.0);
        assert!(
            sag.tripped,
            "0.6 pu starts the zero-length window: the same step trips"
        );
        assert_eq!(sag.trip_reason, trip_reason::UV1);
    }

    /// The enter-service window's bounds are inside the window (IEEE
    /// 1547-2018 clauses 4.10.2/4.10.3 defaults: V in [0.917, 1.05] pu, f
    /// in [59.5, 60.1] Hz): a restored bus at a bound accumulates the
    /// delay; a step just outside it resets the accumulation.
    #[test]
    fn enter_service_windows_include_their_bounds() {
        for (v, f, inside) in [
            (1.05, 60.1, true),
            (0.917, 59.5, true),
            (1.0001, 60.1, true),
            (1.0501, 60.0, false),
            (0.9169, 60.0, false),
            (1.0, 60.1001, false),
            (1.0, 59.4999, false),
        ] {
            let mut ctrl = controller(&cat2(), 5000.0);
            let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
            assert!(trip.tripped, "the 60 s sag trips UV1");
            let out = one_step(&mut ctrl, v, f, 60.0, 2700.0);
            assert!(out.tripped, "({v} pu, {f} Hz): the latch still holds");
            let expected = if inside { 60.0 } else { 0.0 };
            assert_eq!(
                out.enter_service_s, expected,
                "({v} pu, {f} Hz): the accumulation must be {expected} s"
            );
        }
    }

    /// A disturbance that ends inside the ride-through window resets the
    /// accumulator: the window is per-disturbance, not cumulative.
    #[test]
    fn recovery_resets_the_ride_through_accumulator() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        let normal = one_step(&mut ctrl, 1.0, 60.0, 5.0, 2700.0);
        assert!(!normal.tripped);
        assert_eq!(normal.ride_through_s, 0.0, "the accumulator reset");
        let ride = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(!ride.tripped, "a fresh disturbance starts a fresh window");
    }

    /// The eight accumulators are independent per-point timers: one
    /// point's excursion never gates another's timing. A step that leaves
    /// one band while another holds resets the first point's accumulator
    /// alone, and a fresh excursion in the first band starts a fresh
    /// window while the second point's keeps running.
    #[test]
    fn each_points_accumulator_runs_independently_of_the_others() {
        let mut ctrl = controller(&cat2(), 5000.0);
        // Both bands hold at once: UV1 (0.45 <= 0.6 < 0.70) and OF1
        // (61.5 > 61.2) accumulate together.
        let both = one_step(&mut ctrl, 0.6, 61.5, 5.0, 2700.0);
        assert!(!both.tripped, "5 s is inside both windows");
        assert_eq!(ctrl.state().uv1_s, 5.0);
        assert_eq!(ctrl.state().of1_s, 5.0);

        // UV1's band clears while OF1's holds: UV1's window resets
        // alone, OF1's accumulated time is untouched.
        let of_only = one_step(&mut ctrl, 1.0, 61.5, 5.0, 2700.0);
        assert!(!of_only.tripped);
        assert_eq!(
            ctrl.state().uv1_s,
            0.0,
            "UV1's recovery resets UV1's timer alone"
        );
        assert_eq!(
            ctrl.state().of1_s,
            10.0,
            "OF1's window does not borrow UV1's recovery"
        );

        // UV1's band returns while OF1's clears: UV1 starts a fresh
        // window, OF1's resets alone.
        let uv_only = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(!uv_only.tripped);
        assert_eq!(ctrl.state().uv1_s, 5.0, "a fresh UV1 disturbance");
        assert_eq!(
            ctrl.state().of1_s,
            0.0,
            "OF1's recovery resets OF1's timer alone"
        );

        // Neither band holds: both timers are zero.
        let neither = one_step(&mut ctrl, 1.0, 60.0, 5.0, 2700.0);
        assert!(!neither.tripped);
        assert_eq!(ctrl.state().max_accumulator_s(), 0.0);
    }

    /// The trip's published window is the firing point's own. A 0.4 pu sag
    /// sits below both UV2's 0.45 pu and UV1's 0.70 pu, so both on-delay
    /// timers integrate; the deep point fires first (its 0.16 s window)
    /// and the ride-through channel reports that window, not UV1's 10 s
    /// timer that ran on the same excursion. The clearing time is each
    /// point's own maximum; a trip is not evidence another band's window
    /// elapsed.
    #[test]
    fn a_trip_publishes_the_firing_points_own_window() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let deep = one_step(&mut ctrl, 0.4, 60.0, 900.0, 2700.0);
        assert!(deep.tripped);
        assert_eq!(
            deep.trip_reason,
            trip_reason::UV2,
            "the deep point is the governing one"
        );
        assert_eq!(
            deep.ride_through_s, 0.16,
            "UV2's window is the one the firing step reached"
        );
        assert_eq!(
            ctrl.state().max_accumulator_s(),
            0.0,
            "the trip spends every point's timer"
        );
    }

    /// A simultaneous voltage and frequency excursion runs both trip paths
    /// at once. Every point integrates independently, so a step that
    /// completes both windows trips on the step: the reason is the firing
    /// point in the tables' fixed order (the voltage points are visited
    /// before the frequency points, and the deeper point before the
    /// shallower within a class), and the ride-through channel reports
    /// that point's window rather than the longer frequency window the
    /// same excursion also completed. The trip spends all of them.
    #[test]
    fn a_simultaneous_voltage_and_frequency_excursion_names_the_voltage_point() {
        // 0.6 pu completes UV1's 10 s window; 61.5 Hz completes OF1's
        // 300 s window on the same 300 s step.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 0.6, 61.5, 300.0, 2700.0);
        assert!(out.tripped, "a step that completes either window trips");
        assert_eq!(
            out.trip_reason,
            trip_reason::UV1,
            "the voltage point is visited first: a step that completes both \
             windows names it"
        );
        assert_eq!(
            out.ride_through_s, 10.0,
            "the published window is UV1's 10 s, not OF1's 300 s"
        );
        assert_eq!(
            ctrl.state().max_accumulator_s(),
            0.0,
            "the trip spends both excursions' timers"
        );

        // The deeper point wins within a class: 1.25 pu completes OV2's
        // 0.16 s window before OV1's 2.0 s one.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.25, 60.0, 900.0, 0.0);
        assert_eq!(out.trip_reason, trip_reason::OV2);
        assert_eq!(out.ride_through_s, 0.16);
    }

    // -- The frequency-droop shape. --

    /// The droop's shape beyond the deadband: linear from the
    /// pre-disturbance output at 1/(60·k) pu per Hz. At 60.536 Hz
    /// (0.5 Hz beyond the 60.036 edge) the reference is p_pre − 1/6 pu.
    #[test]
    fn over_frequency_droop_ramps_down_linearly_from_the_deadband_edge() {
        let mut ctrl = controller(&cat2(), 5000.0);
        // Baseline output 0.9 pu (4500 W of 5000 W).
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let out = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        assert!(!out.tripped);
        // 0.5 Hz / (60 * 0.05) = 1/6 pu down from the 0.9 pu latch.
        let expected_w = (0.9 - 1.0 / 6.0) * 5000.0;
        assert!(
            (out.p_ref_w - expected_w).abs() < 1e-9,
            "droop reference {} must be {expected_w}",
            out.p_ref_w
        );
        assert!((out.fw_adj_pu - (-1.0 / 6.0)).abs() < 1e-12);

        // Exactly at the deadband edge: no adjustment.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let out = one_step(&mut ctrl, 1.0, 60.0 + 0.036, 900.0, 4500.0);
        assert_eq!(out.p_ref_w, 4500.0);
        assert_eq!(out.fw_adj_pu, 0.0);
    }

    /// The under-frequency leg ramps up toward the available injection,
    /// capped at it: a PV running at its available output cannot respond
    /// upward; a curtailed one restores output.
    #[test]
    fn under_frequency_droop_ramps_up_capped_at_availability() {
        // At available output: the cap binds, no headroom.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let out = ctrl
            .step(1.0, 59.5, 900.0, true, 4500.0, 4500.0, 0.0)
            .expect("valid step");
        assert!(!out.tripped);
        assert_eq!(out.p_ref_w, 4500.0, "the availability cap binds");
        assert_eq!(out.fw_adj_pu, 0.0);

        // Curtailed to 0.5 pu with 0.9 pu available: 59.5 Hz is 0.464 Hz
        // below the 59.964 edge; the ramp is 0.464/3 = 0.154667 pu up
        // from the 0.5 pu latch, under the 0.9 pu cap.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = ctrl
            .step(1.0, 60.0, 900.0, true, 2500.0, 4500.0, 0.0)
            .expect("valid step");
        let out = ctrl
            .step(1.0, 59.5, 900.0, true, 2500.0, 4500.0, 0.0)
            .expect("valid step");
        let expected_pu = 0.5 + (59.964 - 59.5) / 3.0;
        assert!((out.p_ref_w - expected_pu * 5000.0).abs() < 1e-9);
        assert!((out.p_ref_w - 2500.0).abs() > 1.0, "the ramp moved output");
    }

    /// The down-ramp's mirror of the up-ramp's availability cap: the
    /// reference never leaves the deliverable window (the floor below,
    /// the available injection above). The anchor is the crossing step's
    /// operating point; a capability that tightened since the crossing (a
    /// falling irradiance, a deepening demand-response shed) must govern
    /// the reference the same way it governs the model's own output.
    #[test]
    fn over_frequency_reference_is_capped_at_the_available_injection() {
        let mut ctrl = controller(&cat2(), 5000.0);
        // The crossing step: the excursion begins at a 0.9 pu operating
        // point (4500 W of 5000 W), so the anchor latches at 0.9 pu and
        // 60.536 Hz's ask is 0.9 - 0.5/3 = 0.7333 pu.
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let _ = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        // The capability tightened to 0.2 pu (1000 W) inside the held
        // excursion: the stale anchor's ask (3666.67 W) exceeds the
        // available injection and the cap binds at it.
        let out = ctrl
            .step(1.0, 60.536, 900.0, true, 1000.0, 1000.0, 0.0)
            .expect("valid step");
        assert!(!out.tripped);
        assert_eq!(
            out.p_ref_w, 1000.0,
            "the down-ramp's reference is capped at the available injection"
        );
        assert!((out.fw_adj_pu - (0.2 - 0.9)).abs() < 1e-12);
    }

    /// The deliverable window's two ends compose in a fixed order: the
    /// floor-bounded ask, capped at the available injection last. When a
    /// caller's availability sits below its floor the pair is
    /// contradictory in injection space (the DER cannot reach the floor's
    /// injection), and the physical cap governs: the reference is the
    /// availability, never the floor's unreachable ask. Both ramp
    /// directions compose the same way.
    #[test]
    fn the_availability_caps_the_reference_below_the_floor() {
        // Over-frequency: a 0.9 pu output asks 0.9 - 0.5/3 = 0.7333 pu;
        // the floor is 0.2 pu (1000 W) and the availability 0.1 pu
        // (500 W), below it.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let down = ctrl
            .step(1.0, 60.536, 900.0, true, 4500.0, 500.0, 1000.0)
            .expect("valid step");
        assert_eq!(
            down.p_ref_w, 500.0,
            "the availability composes last and caps the floor-bounded ask"
        );

        // Under-frequency: the up-ramp's ask (0.9 + 0.154667 pu) caps at
        // the same availability.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let up = ctrl
            .step(1.0, 59.5, 900.0, true, 4500.0, 500.0, 1000.0)
            .expect("valid step");
        assert_eq!(up.p_ref_w, 500.0);
    }

    /// The pre-disturbance anchor is the model's undrooped output at the
    /// step the deadband is crossed. A controller whose very first step is
    /// the excursion has no earlier step to read, and that step's own
    /// operating point is the pre-disturbance output: an absent history is
    /// not a zero anchor (a zero anchor would curtail the DER to the
    /// injection floor for the whole excursion).
    #[test]
    fn droop_anchors_on_the_step_the_deadband_is_crossed() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        assert!(!out.tripped);
        // 0.5 Hz beyond the 60.036 edge at 1/3 pu per Hz = 1/6 pu down
        // from the 0.9 pu the model delivers this step.
        let expected_w = (0.9 - 1.0 / 6.0) * 5000.0;
        assert!(
            (out.p_ref_w - expected_w).abs() < 1e-9,
            "the ramp starts from the 0.9 pu operating point: expected \
             {expected_w} W, got {} W",
            out.p_ref_w
        );
        assert!((out.fw_adj_pu + 1.0 / 6.0).abs() < 1e-12);
    }

    /// The droop's shape over the governed frequency range: constant at
    /// the pre-disturbance output inside the deadband, linearly decreasing
    /// beyond each edge at 1/(60 x 0.05) pu per Hz, capped at the
    /// available injection on the under-frequency side, and monotone
    /// non-increasing in frequency throughout (an over-frequency rise
    /// would inject harder the worse the over-frequency gets).
    #[test]
    fn droop_shape_is_monotone_over_the_full_frequency_range() {
        // 59.0 Hz to 61.0 Hz sits inside every default trip band's
        // ride-through side (UF1's 58.5 and OF1's 61.2 never see it), so
        // the sweep measures the droop shape alone.
        let mut ctrl = controller(&cat2(), 5000.0);
        let mut prev = f64::INFINITY;
        for i in 0..=2000 {
            let f = 59.0 + 0.001 * i as f64;
            let out = ctrl
                .step(1.0, f, 900.0, true, 4500.0, 5000.0, 0.0)
                .expect("valid step");
            assert!(!out.tripped, "the sweep stays out of every trip band");
            // The tolerance is far below one sweep step's 1.67 W, so it
            // admits the pu-ratio rounding only, not a rise.
            assert!(
                out.p_ref_w <= prev + 1e-9,
                "the reference rose with frequency at {f} Hz: {prev} -> {}",
                out.p_ref_w
            );
            if (59.964..=60.036).contains(&f) {
                assert!(
                    (out.p_ref_w - 4500.0).abs() < 1e-9,
                    "inside the deadband the reference is the 4500 W anchor, \
                     got {} W at {f} Hz",
                    out.p_ref_w
                );
            }
            if i == 0 {
                assert!(
                    (out.p_ref_w - 5000.0).abs() < 1e-9,
                    "the under-frequency ramp caps at the available 5000 W, \
                     got {} W",
                    out.p_ref_w
                );
            }
            prev = out.p_ref_w;
        }
        let expected_w = (0.9 - (61.0 - 60.036) / 3.0) * 5000.0;
        assert!(
            (prev - expected_w).abs() < 1e-6,
            "at 61.0 Hz the ramp is 0.9 - 0.32133 pu = {expected_w} W, \
             got {prev} W"
        );
    }

    /// The droop's pre-disturbance latch holds while the excursion holds
    /// and re-latches from the output on recovery: two identical
    /// excursions ramp from the same base, not a ratcheted one.
    #[test]
    fn droop_latch_holds_through_the_excursion_and_resets_after() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        let first = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        let second = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        assert_eq!(first.p_ref_w, second.p_ref_w, "the latch holds");

        // Back inside the deadband: the output returns to normal and the
        // next excursion re-latches from it.
        let recovered = one_step(&mut ctrl, 1.0, 60.0, 900.0, 4500.0);
        assert_eq!(recovered.p_ref_w, 4500.0);
        assert_eq!(recovered.fw_adj_pu, 0.0);
        let again = one_step(&mut ctrl, 1.0, 60.536, 900.0, 4500.0);
        assert_eq!(again.p_ref_w, first.p_ref_w);
    }

    /// The over-frequency ramp's floor: a bidirectional inverter can be
    /// driven into import up to the floor the caller passes (the battery's
    /// charge limit); a generation-only inverter's floor is zero.
    #[test]
    fn over_frequency_floor_stops_the_ramp() {
        // Generation-only: the ramp cannot go below zero. A 63.5 Hz step
        // is 3.464 Hz beyond the deadband edge, 1.155 pu of ramp, beyond
        // the 0.9 pu the inverter delivers: the reference floors at zero
        // injection.
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = ctrl
            .step(1.0, 63.5, 900.0, true, 4500.0, 4500.0, 0.0)
            .expect("valid step");
        assert_eq!(out.p_ref_w, 0.0, "the ramp floors at zero injection");

        // The default trip tables bound a full-output inverter's reach:
        // at OF1's 61.2 Hz edge the ramp is (61.2 - 60.036)/3 = 0.388 pu,
        // so a 1.0 pu output's reference cannot reach the floor before a
        // trip fires. The floor is not reserved for the override surface
        // though: a partly loaded inverter's ramp can reach it inside a
        // trip band (pinned below). With the frequency trip points
        // widened, a 64 Hz excursion ramps a discharging inverter down
        // through zero into import, and the floor (the -2000 W charge
        // limit) stops the ramp at -0.4 pu of the 5000 W rating.
        let settings = Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatII),
            grid_code: None,
            overrides: Some(crate::der1547::Der1547Overrides {
                of1_hz: Some(61.2),
                of1_s: Some(10_000.0),
                of2_hz: Some(70.0),
                of2_s: Some(0.16),
                ..Default::default()
            }),
        };
        let mut ctrl = controller(&settings, 5000.0);
        let _ = ctrl
            .step(1.0, 60.0, 900.0, true, 4500.0, 4500.0, -2000.0)
            .expect("valid step");
        let out = ctrl
            .step(1.0, 64.0, 900.0, true, 4500.0, 4500.0, -2000.0)
            .expect("valid step");
        assert!((out.p_ref_w + 2000.0).abs() < 1e-9);
        assert!(!out.tripped, "no trip point fires inside the widened band");
    }

    /// The droop's floor may bind inside a trip band while the ride-through
    /// timer runs: a partly loaded inverter's 0.388 pu reach at OF1's edge
    /// is more than its output, so the frequency-Watt function curtails it
    /// to zero injection and it still rides the window (the trip, not the
    /// floor, is the disconnection).
    #[test]
    fn the_droop_floor_binds_inside_a_trip_band_for_a_partly_loaded_inverter() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let mut out = ctrl
            .step(1.0, 61.5, 60.0, true, 1500.0, 1500.0, 0.0)
            .expect("valid step");
        assert!(!out.tripped, "60 s is inside OF1's 300 s window");
        assert_eq!(
            out.p_ref_w, 0.0,
            "0.3 pu of output less the 0.488 pu ramp floors at zero injection"
        );
        assert!((out.fw_adj_pu + 0.3).abs() < 1e-12);
        assert_eq!(out.ride_through_s, 60.0);

        for _ in 0..4 {
            out = ctrl
                .step(1.0, 61.5, 60.0, true, 1500.0, 1500.0, 0.0)
                .expect("valid step");
        }
        assert!(out.tripped, "the 300 s window completes on the fifth step");
        assert_eq!(out.trip_reason, trip_reason::OF1);
        assert_eq!(
            out.ride_through_s, 300.0,
            "the firing step reports the window it reached"
        );
        // The trip and the droop engage on the same step: the trip wins
        // and the step takes no frequency-Watt adjustment. The published
        // adjustment is the step's outcome, not a value the spent anchor
        // would compute.
        assert_eq!(
            out.fw_adj_pu, 0.0,
            "a firing step takes no droop adjustment"
        );
        assert_eq!(ctrl.state().fw_p_pre_pu, None, "the trip clears the anchor");
    }

    /// The bitwise guard: when the droop's reference coincides with the
    /// model's own output in per unit, the outcome carries the model's
    /// value bitwise, so a caller's exact comparison leaves the undrooped
    /// path untouched. 2795 W of a 5000 W rating is a value whose per-unit
    /// round trip is not the identity (0.559 x 5000 returns
    /// 2795.0000000000005), so a layer that rebuilt the reference from its
    /// per-unit form would hand the caller a different number.
    #[test]
    fn the_reference_is_bitwise_the_models_output_when_the_droop_is_inactive() {
        let p_normal_w = 2795.0;
        assert_ne!(
            p_normal_w / 5000.0 * 5000.0,
            p_normal_w,
            "the hand-computed witness: the round trip moves this value"
        );
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = ctrl
            .step(1.0, 60.0, 900.0, true, p_normal_w, p_normal_w, 0.0)
            .expect("valid step");
        assert!(!out.tripped);
        assert_eq!(
            out.p_ref_w, p_normal_w,
            "the inactive droop's reference is the model's own value bitwise"
        );
        assert_eq!(out.fw_adj_pu, 0.0);
    }

    // -- Return to service (the reconnection delay). --

    /// The reconnection delay's pin: after a trip, the inverter stays
    /// offline until the bus has held the enter-service windows for the
    /// delay (300 s default). At 60 s steps the fifth restored step
    /// completes the 300 s.
    #[test]
    fn reconnection_waits_out_the_enter_service_delay() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        assert!(trip.tripped);

        let mut out = trip;
        for step in 1..=5 {
            out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
            if step < 5 {
                assert!(out.tripped, "step {step}: the delay has not completed");
                assert_eq!(out.p_ref_w, 0.0);
                assert!((out.enter_service_s - 60.0 * step as f64).abs() < 1e-9);
            }
        }
        assert!(!out.tripped, "300 s accumulated: reconnected");
        assert_eq!(out.p_ref_w, 2700.0, "the reconnected step produces");
    }

    /// The delay is a minimum, not the window's substitute: an operator
    /// who sets it to zero (the surface admits 0.0) does not waive the
    /// enter-service windows. A zero-length wait still needs an in-window
    /// step, exactly as a zero clearing time still needs the trip point's
    /// condition: a controller that reconnected on an out-of-window step
    /// would energize the inverter's full output into the disturbance the
    /// windows exist to keep it out of.
    #[test]
    fn a_zero_enter_service_delay_still_honours_the_windows() {
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                es_delay_s: Some(0.0),
                ..Default::default()
            }),
        };
        let mut ctrl = controller(&settings, 5000.0);
        let trip = one_step(&mut ctrl, 0.4, 60.0, 900.0, 2700.0);
        assert!(
            trip.tripped,
            "0.4 pu starts UV2's window: the same step trips"
        );

        // 0.3 pu is outside the enter-service windows (below 0.917 pu)
        // and still a fault: the latch holds whatever the delay.
        let out = one_step(&mut ctrl, 0.3, 60.0, 900.0, 2700.0);
        assert!(
            out.tripped,
            "a zero delay does not waive the enter-service windows"
        );
        assert_eq!(out.p_ref_w, 0.0, "the latched inverter produces nothing");
        assert_eq!(
            out.enter_service_s, 0.0,
            "an out-of-window step accrues nothing"
        );

        // The first in-window step completes the zero-length delay.
        let out = one_step(&mut ctrl, 1.0, 60.0, 900.0, 2700.0);
        assert!(
            !out.tripped,
            "inside the windows a zero delay completes on the first step"
        );
        assert_eq!(out.p_ref_w, 2700.0);
    }

    /// The enter-service windows gate the delay: a restored bus outside
    /// them (0.8 pu, still inside the ride-through band) does not count
    /// toward reconnection.
    #[test]
    fn reconnection_counts_only_inside_the_enter_service_windows() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        assert!(trip.tripped);

        // 0.8 pu is above UV1's 0.70 (no fresh trip) but below the
        // enter-service window's 0.917: the latch holds and the delay
        // resets.
        let out = one_step(&mut ctrl, 0.8, 60.0, 900.0, 2700.0);
        assert!(out.tripped, "the latch holds on an out-of-window bus");
        assert_eq!(out.p_ref_w, 0.0, "the latch holds: no output");
        assert_eq!(out.enter_service_s, 0.0, "out of window: reset");

        // Restoration inside the windows: the delay runs from zero.
        let out = one_step(&mut ctrl, 1.0, 60.0, 900.0, 2700.0);
        assert!(!out.tripped);
        assert_eq!(out.p_ref_w, 2700.0, "900 s clears the 300 s delay at once");
    }

    /// A chattering grid restarts the delay: the enter-service
    /// accumulation is in-window time, and an out-of-window step (a sag
    /// again before the delay completed) spends it. The restored stretch
    /// must then hold the whole delay from zero.
    #[test]
    fn a_sag_inside_the_delay_restarts_the_enter_service_accumulation() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        assert!(trip.tripped);

        // Two restored steps accumulate 120 s, then the grid sags again.
        for step in 1..=2 {
            let out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
            assert!(out.tripped, "step {step}: the delay has not completed");
            assert_eq!(out.enter_service_s, 60.0 * step as f64);
        }
        let sag_again = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        assert!(sag_again.tripped, "the latch holds through the second sag");
        assert_eq!(
            sag_again.enter_service_s, 0.0,
            "the out-of-window step spends the accumulation: the delay \
             restarts, it does not resume"
        );

        // The restored stretch must hold the whole delay from zero: four
        // 60 s steps ride offline, the fifth reconnects.
        let mut out = sag_again;
        for step in 1..=5 {
            out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
            assert_eq!(out.tripped, step < 5, "step {step}");
        }
        assert_eq!(out.p_ref_w, 2700.0, "the reconnected step produces");
    }

    /// The reconnection re-acquires the droop anchor: the trip cleared
    /// the pre-disturbance latch, so the first excursion after the return
    /// to service ramps from the output the reconnected inverter
    /// delivers, not from the spent trip's anchor (a stale anchor would
    /// ramp from a higher output than the pre-disturbance one: the wrong
    /// direction for an over-frequency droop). The reconnected step
    /// itself produces the model's own output.
    #[test]
    fn reconnection_reacquires_the_droop_anchor() {
        let mut ctrl = controller(&cat2(), 5000.0);
        // 0.9 pu at nominal, then the sag trips (60 s clears UV1's 10 s
        // window).
        let _ = one_step(&mut ctrl, 1.0, 60.0, 60.0, 4500.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 4500.0);
        assert!(trip.tripped);

        // Five restored 60 s steps complete the 300 s delay; the model's
        // output is 2500 W by the reconnection.
        let mut out = trip;
        for step in 1..=5 {
            out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2500.0);
            if step < 5 {
                assert!(out.tripped, "step {step}: the delay is still running");
            }
        }
        assert!(!out.tripped, "the fifth restored step reconnects");
        assert_eq!(
            out.p_ref_w, 2500.0,
            "the reconnected step produces the model's own output"
        );

        // The first post-reconnection excursion ramps from the
        // reconnected 0.5 pu operating point: 0.5 Hz beyond the 60.036 Hz
        // edge at 1/3 pu per Hz is 1/6 pu down. A stale pre-trip anchor
        // (0.9 pu) would put the reference at 3666.67 W, above the
        // pre-disturbance output.
        let excursion = one_step(&mut ctrl, 1.0, 60.536, 60.0, 2500.0);
        let expected_w = (0.5 - 1.0 / 6.0) * 5000.0;
        assert!(
            (excursion.p_ref_w - expected_w).abs() < 1e-9,
            "the ramp anchors on the reconnected operating point: expected \
             {expected_w} W, got {} W",
            excursion.p_ref_w
        );
    }

    /// A utility outage resets the trip timers and the droop latch but
    /// keeps a latched trip; the islanded bus's nominal voltage counts
    /// toward the enter-service delay.
    #[test]
    fn outage_resets_timers_and_keeps_the_trip_latch() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0); // 5 s into UV1

        // The outage step: timers reset, the inverter is not tripped by
        // the layer (the caller's dead-bus gate handles the power).
        let out = ctrl
            .step(0.0, 60.0, 900.0, false, 2700.0, 2700.0, 0.0)
            .expect("valid step");
        assert!(!out.tripped);
        assert_eq!(out.p_ref_w, 2700.0, "the layer defers to the outage gate");
        assert_eq!(out.ride_through_s, 0.0, "the timers reset");

        // A fresh disturbance after the outage starts a fresh window.
        let ride = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(!ride.tripped);

        // Consecutive outage steps are the same reset, so the part-spent
        // window the ride left does not survive an outage step either: the
        // branch carries no state of its own across an outage.
        let again = ctrl
            .step(0.0, 60.0, 900.0, false, 2700.0, 2700.0, 0.0)
            .expect("valid step");
        assert!(!again.tripped, "no outage step trips an online inverter");
        assert_eq!(again.p_ref_w, 2700.0);
        assert_eq!(again.ride_through_s, 0.0, "the part-spent window resets");
        assert_eq!(ctrl.state().max_accumulator_s(), 0.0);
        assert_eq!(ctrl.state().fw_p_pre_pu, None);

        // A latched trip survives the outage step (the caller's dead-bus
        // gate holds the power at zero either way), and the islanded bus
        // (1.0 pu, in the enter-service windows) accumulates the delay.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.4, 60.0, 900.0, 2700.0); // UV2 trips
        let out = ctrl
            .step(0.0, 60.0, 900.0, false, 2700.0, 2700.0, 0.0)
            .expect("valid step");
        assert!(out.tripped, "the latch holds through the outage step");
        assert_eq!(out.p_ref_w, 0.0);
        let islanded = ctrl
            .step(1.0, 60.0, 900.0, false, 2700.0, 2700.0, 0.0)
            .expect("valid step");
        assert!(!islanded.tripped, "900 s inside the windows reconnects");
        assert_eq!(islanded.p_ref_w, 2700.0, "the reconnected step produces");
    }

    /// The trip latch carries no running ride-through window: the firing
    /// step reports the window it reached (the clearing time is a
    /// maximum), and the latched inverter's per-disturbance timers are
    /// spent. The ride-through measurement is per excursion
    /// (`der1547_ride_through_s` "resets when the condition clears or the
    /// point trips"), so a mid-trip checkpoint carries no stale window
    /// either.
    #[test]
    fn the_trip_latch_carries_no_running_ride_through_window() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let ride = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert_eq!(ride.ride_through_s, 5.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        assert!(trip.tripped);
        assert_eq!(
            trip.ride_through_s, 10.0,
            "the firing step reports the window it reached"
        );
        assert_eq!(
            ctrl.state().max_accumulator_s(),
            0.0,
            "the latched inverter's ride-through timers are spent"
        );
        assert_eq!(ctrl.state().uv1_s, 0.0);

        // The next step (still tripped) keeps the latch and reports no
        // window; the accumulation toward return-to-service is its own.
        let latched = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
        assert!(latched.tripped);
        assert_eq!(latched.ride_through_s, 0.0);
        assert_eq!(latched.enter_service_s, 60.0);
    }

    /// A trip band that holds on a reconnection-delay step neither re-fires
    /// the trip nor renames it: the latch's reason is the one the trip set,
    /// and the enter-service clock is the windows' alone. A deeper band (a
    /// 0.4 pu sag inside UV2's band while a UV1 latch holds) leaves the
    /// reason at UV1, re-runs no window, and its out-of-window reading
    /// spends the clock exactly as any other out-of-window step does.
    #[test]
    fn a_trip_band_on_a_delay_step_restates_neither_the_reason_nor_the_clock() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let trip = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        assert_eq!(trip.trip_reason, trip_reason::UV1);
        let wait = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
        assert_eq!(wait.enter_service_s, 60.0, "the restored step accrues");

        // 0.4 pu is inside UV2's band and outside the enter-service
        // windows: the latched inverter keeps its own reason and spends the
        // clock. A re-evaluating latch would name UV2 and restart the
        // delay from a fresh trip.
        let deeper = one_step(&mut ctrl, 0.4, 60.0, 60.0, 2700.0);
        assert!(deeper.tripped, "the latch holds through the deeper band");
        assert_eq!(
            deeper.trip_reason,
            trip_reason::UV1,
            "the latch keeps the reason its own trip set"
        );
        assert_eq!(
            deeper.ride_through_s, 0.0,
            "no point's window runs while the latch holds"
        );
        assert_eq!(
            deeper.enter_service_s, 0.0,
            "0.4 pu is outside the windows: the clock is spent, not re-timed"
        );
        assert_eq!(ctrl.state().max_accumulator_s(), 0.0);
        assert_eq!(ctrl.state().trip_reason, trip_reason::UV1);

        // The restored stretch then holds the whole delay from zero.
        for step in 1..=5 {
            let out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
            assert_eq!(out.tripped, step < 5, "step {step}");
        }
    }

    /// A non-finite bus voltage or frequency de-energizes the inverter
    /// and, on an untripped controller, trips it with the input-invalid
    /// reason code, latched like the standard trips. A poisoned grid
    /// state is evidence about no table's condition: NaN fails every
    /// band comparison, so the layer cannot evaluate the step, and the
    /// return to service runs the enter-service procedure rather than
    /// resuming on data the reading did not vouch for. On an
    /// already-tripped controller the poison changes nothing: the latch
    /// keeps its fired reason and its part-spent enter-service wait
    /// carries.
    #[test]
    fn a_non_finite_bus_reading_trips_the_untripped_inverter_and_carries_a_latched_one() {
        // A latched controller with a part-spent enter-service wait: the
        // poisoned step de-energizes, keeps the fired condition, and
        // carries the wait (60 s) unadvanced and unreset.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.6, 60.0, 60.0, 2700.0);
        let wait = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
        assert_eq!(wait.enter_service_s, 60.0);
        let poisoned = ctrl
            .step(1.0, f64::NAN, 60.0, true, 2700.0, 2700.0, 0.0)
            .expect("the fail-safe is not an error");
        assert!(poisoned.tripped, "the poisoned step is de-energized");
        assert_eq!(
            poisoned.trip_reason,
            trip_reason::UV1,
            "the latched arm's own publication shape: the reason the latch holds"
        );
        assert_eq!(poisoned.p_ref_w, 0.0);
        assert_eq!(poisoned.ride_through_s, 0.0);
        assert_eq!(
            poisoned.enter_service_s, 60.0,
            "the wait neither advances (120) nor resets (0): it carries"
        );
        assert!(ctrl.state().tripped, "the poison does not clear a latch");
        assert_eq!(
            ctrl.state().trip_reason,
            trip_reason::UV1,
            "the latch keeps its own reason"
        );

        // A poisoned voltage on an untripped controller mid-ride-through:
        // the fail-safe TRIP fires, latched with its own code, and the
        // return to service runs the enter-service procedure from zero.
        // The red state at the parent published a reasonless trip
        // (reason 0, "none") with no latch and carried the part-spent
        // window, resuming the ride on the next finite step: a poison
        // mid-ride is the same cannot-evaluate state a dead bus is, and
        // riding resumed on data the reading did not vouch for.
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        let poisoned = ctrl
            .step(f64::NAN, 60.0, 60.0, true, 2700.0, 2700.0, 0.0)
            .expect("the fail-safe is not an error");
        assert!(poisoned.tripped);
        assert_eq!(
            poisoned.trip_reason,
            trip_reason::INPUT_INVALID,
            "the fail-safe names its own condition"
        );
        assert!(
            ctrl.state().tripped,
            "the fail-safe latches like the others"
        );
        assert_eq!(ctrl.state().trip_reason, trip_reason::INPUT_INVALID);
        // The enter-service windows and delay (the Category II default
        // 300 s) complete in five nominal 60 s steps: the reconnect.
        let mut reconnected = false;
        for _ in 0..5 {
            let out = one_step(&mut ctrl, 1.0, 60.0, 60.0, 2700.0);
            reconnected |= !out.tripped;
        }
        assert!(reconnected, "the enter-service procedure completes");
    }

    /// The published description names every code the vocabulary
    /// publishes, in code order. The red state at the parent stopped at
    /// 8.0 = of2 while `LABELS` had grown to ten: the one text the three
    /// equipment writers declare the channel with did not disclose the
    /// fail-safe's code.
    #[test]
    fn the_published_description_names_every_trip_code() {
        for (code, label) in trip_reason::LABELS.iter().enumerate() {
            assert!(
                trip_reason::DESCRIPTION.contains(&format!("{code}.0 = {label}")),
                "the description names code {code} ({label})"
            );
        }
    }

    // -- The state's checkpoint round trip. --

    #[test]
    fn state_round_trips_through_serde() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let _ = one_step(&mut ctrl, 0.6, 60.0, 5.0, 2700.0);
        let _ = one_step(&mut ctrl, 1.0, 60.536, 900.0, 2700.0);

        let bytes = postcard::to_allocvec(&ctrl.state).expect("serializable state");
        let restored: Der1547State = postcard::from_bytes(&bytes).expect("decodable state");
        assert_eq!(restored, ctrl.state);

        let mut other = controller(&cat2(), 5000.0);
        other.restore_state(restored);
        // The restored controller reproduces the same step.
        let a = one_step(&mut ctrl, 1.0, 60.536, 900.0, 2700.0);
        let b = one_step(&mut other, 1.0, 60.536, 900.0, 2700.0);
        assert_eq!(a, b);
    }

    // -- The unconfigured layer's excursion detector. --

    #[test]
    fn excursion_detector_matches_the_widest_watch_band() {
        let n = IEEE1547_NOMINAL_FREQ_HZ;
        // Inside every category's continuous band: no excursion.
        assert!(!Der1547Controller::excursion_present(1.0, 60.0, n));
        assert!(!Der1547Controller::excursion_present(0.95, 60.0, n));
        assert!(!Der1547Controller::excursion_present(1.05, 59.0, n));

        // Below Cat III's UV1 (0.88): the widest undervoltage watch.
        assert!(Der1547Controller::excursion_present(0.87, 60.0, n));
        assert!(Der1547Controller::excursion_present(0.5, 60.0, n));
        // Above OV1 (1.10).
        assert!(Der1547Controller::excursion_present(1.11, 60.0, n));
        // Frequency: 58.5 Hz and 61.2 Hz are the exact watch bounds at 60 Hz.
        assert!(!Der1547Controller::excursion_present(1.0, 58.5, n));
        assert!(!Der1547Controller::excursion_present(1.0, 61.2, n));
        assert!(Der1547Controller::excursion_present(1.0, 58.49, n));
        assert!(Der1547Controller::excursion_present(1.0, 61.21, n));
    }

    /// The unconfigured watch band on a 50 Hz service is the primary-source
    /// continuous-operation band shared by EN 50549-1 and IEC 61727:
    /// `[0.85, 1.10] pu` and `[49.0, 51.0] Hz`.
    #[test]
    fn excursion_detector_uses_the_50hz_watch_band_on_a_50hz_service() {
        // 50.0 Hz nominal is well inside the band: no excursion.
        assert!(!Der1547Controller::excursion_present(1.0, 50.0, 50.0));
        // The exact boundaries are inside the band.
        assert!(!Der1547Controller::excursion_present(1.0, 49.0, 50.0));
        assert!(!Der1547Controller::excursion_present(1.0, 51.0, 50.0));
        // Just outside them is an excursion.
        assert!(Der1547Controller::excursion_present(1.0, 48.99, 50.0));
        assert!(Der1547Controller::excursion_present(1.0, 51.01, 50.0));
        // The voltage watch band on a 50 Hz service is [0.85, 1.10] pu.
        assert!(!Der1547Controller::excursion_present(0.85, 50.0, 50.0));
        assert!(!Der1547Controller::excursion_present(1.10, 50.0, 50.0));
        assert!(Der1547Controller::excursion_present(0.84, 50.0, 50.0));
        assert!(Der1547Controller::excursion_present(1.11, 50.0, 50.0));
    }

    #[test]
    fn settings_round_trip_through_json() {
        let settings = cat2();
        let json = serde_json::to_string(&settings).expect("serializable");
        assert_eq!(json, r#"{"category":"II"}"#);
        let decoded: Der1547Settings = serde_json::from_str(&json).expect("decodable");
        assert_eq!(decoded, settings);

        let with_overrides = Der1547Settings {
            category: Some(Der1547Category::CatIII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                uv1_s: Some(50.0),
                nominal_freq_hz: Some(50.0),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&with_overrides).expect("serializable");
        let decoded: Der1547Settings = serde_json::from_str(&json).expect("decodable");
        assert_eq!(decoded, with_overrides);

        // Unknown keys are configuration errors.
        let err = serde_json::from_str::<Der1547Settings>(r#"{"category":"II","uv1_s":5.0}"#)
            .expect_err("a top-level unknown key is an error");
        assert!(err.to_string().contains("unknown"), "{err}");
        serde_json::from_str::<Der1547Settings>(r#"{"category":"IV"}"#)
            .expect_err("an unknown category is an error");
    }

    // -- The nominal-frequency-aware profile: a 50 Hz service. --

    /// A 50 Hz profile rides its own nominal, ramps down around its own
    /// deadband edge, trips on under-frequency, and reconnects inside its own
    /// enter-service window. The same profile on the hardcoded 60 Hz tables
    /// would read 50.0 Hz as a deep under-frequency and trip immediately.
    #[test]
    fn a_fifty_hz_profile_rides_droops_trips_and_reconnects_around_fifty_hz() {
        let mut ctrl = Der1547Controller::new(
            &fifty_hz_settings(),
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("a 50 Hz profile on a 50 Hz service");

        // Nominal: no trip, no droop.
        let nominal = one_step(&mut ctrl, 1.0, 50.0, 900.0, 4500.0);
        assert!(!nominal.tripped, "50.0 Hz is nominal on a 50 Hz service");
        assert_eq!(nominal.p_ref_w, 4500.0, "no droop inside the deadband");
        assert_eq!(nominal.fw_adj_pu, 0.0);

        // 50.536 Hz is 0.5 Hz beyond the 50.036 Hz edge: 0.5 / (50 * 0.05) =
        // 0.2 pu down from the 4500 W anchor.
        let droop = one_step(&mut ctrl, 1.0, 50.536, 900.0, 4500.0);
        assert!(!droop.tripped, "50.536 Hz is inside OF1's 51.2 Hz band");
        assert!(
            (droop.p_ref_w - 3500.0).abs() < 1e-9,
            "0.2 pu down from the 4500 W anchor: got {} W",
            droop.p_ref_w
        );
        assert!((droop.fw_adj_pu + 0.2).abs() < 1e-12);

        // Below uf1's 48.5 Hz the profile trips UF1 (a 900 s step clears the
        // default 300 s window).
        let trip = one_step(&mut ctrl, 1.0, 47.0, 900.0, 4500.0);
        assert!(
            trip.tripped,
            "47.0 Hz is below the 50 Hz profile's 48.5 Hz uf1"
        );
        assert_eq!(trip.trip_reason, trip_reason::UF1);

        // 300 s inside the 49.5..50.1 Hz enter-service window reconnects.
        let back = one_step(&mut ctrl, 1.0, 50.0, 300.0, 4500.0);
        assert!(!back.tripped, "300 s inside the 50 Hz enter-service window");
        assert_eq!(back.p_ref_w, 4500.0, "the reconnected step produces");
    }

    /// The under-frequency leg uses the same declared nominal: 49.464 Hz is
    /// 0.5 Hz beyond the 49.964 Hz deadband edge, so a curtailed DER ramps up
    /// by exactly 0.2 pu rather than using the 60 Hz slope denominator.
    #[test]
    fn a_fifty_hz_profile_droops_up_around_its_own_under_frequency_deadband() {
        let mut ctrl = Der1547Controller::new(
            &fifty_hz_settings(),
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("a 50 Hz profile on a 50 Hz service");
        let out = ctrl
            .step(1.0, 49.464, 900.0, true, 2500.0, 5000.0, 0.0)
            .expect("valid step");
        assert!(!out.tripped, "49.464 Hz is above UF1's 48.5 Hz band");
        assert!(
            (out.p_ref_w - 3500.0).abs() < 1e-9,
            "0.2 pu up from the 2500 W anchor: got {} W",
            out.p_ref_w
        );
        assert!((out.fw_adj_pu - 0.2).abs() < 1e-12);
    }

    /// The 60 Hz Category II profile keeps the standard behavior: a 50.0 Hz
    /// disturbance on a 60 Hz service is a deep under-frequency, so the
    /// inverter trips UF2. The nominal-frequency work must not loosen this.
    #[test]
    fn a_sixty_hz_profile_still_trips_uf2_on_a_fifty_hz_disturbance() {
        let mut ctrl = controller(&cat2(), 5000.0);
        let out = one_step(&mut ctrl, 1.0, 50.0, 900.0, 4500.0);
        assert!(
            out.tripped,
            "50.0 Hz is a deep under-frequency on a 60 Hz service"
        );
        assert_eq!(out.trip_reason, trip_reason::UF2);
    }

    /// A non-60 Hz nominal is a different grid code, so every frequency
    /// threshold must be declared explicitly. The error names the owner, the
    /// declared nominal, and every field the operator left at its 60 Hz
    /// default.
    #[test]
    fn a_non_sixty_hz_nominal_requires_every_frequency_override() {
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                nominal_freq_hz: Some(50.0),
                ..Default::default()
            }),
        };
        let err = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect_err("a 50 Hz nominal with no frequency overrides fails closed");
        let message = err.to_string();
        assert!(message.contains(OWNER), "{message}");
        assert!(message.contains("50"), "{message}");
        for field in [
            "uf2_hz",
            "uf1_hz",
            "of1_hz",
            "of2_hz",
            "es_f_low_hz",
            "es_f_high_hz",
        ] {
            assert!(
                message.contains(field),
                "the error must name {field}: {message}"
            );
        }

        // Only the fields still missing are named: dropping one from the
        // complete 50 Hz profile names exactly that one.
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                es_f_high_hz: None,
                ..fifty_hz_overrides()
            }),
        };
        let err = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect_err("the one missing frequency override fails closed");
        let message = err.to_string();
        assert!(message.contains("es_f_high_hz"), "{message}");
        assert!(
            !message.contains("es_f_low_hz"),
            "a declared field is not listed as missing: {message}"
        );

        // Dropping es_f_low_hz (which otherwise defaults to 59.5 > 50.1) must
        // report the missing override rather than a misleading es_f_low > es_f_high error.
        let settings = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                es_f_low_hz: None,
                ..fifty_hz_overrides()
            }),
        };
        let err = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect_err("omitting es_f_low_hz on a 50 Hz profile must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("missing") && message.contains("es_f_low_hz"),
            "omitting es_f_low_hz must list it as missing: {message}"
        );
        assert!(
            !message.contains("es_f_high_hz"),
            "a declared field is not listed as missing: {message}"
        );
    }

    /// The cross-field ordering invariants. Single-stage profiles are
    /// representable (uf2 == uf1 and of1 == of2, as AS/NZS 4777.2 and IEC
    /// 61727 specify); inverted thresholds, deadbands that reach past the
    /// shallower trip point, and a nominal outside the enter-service window
    /// all fail closed, as does a nominal outside [40, 80] Hz.
    #[test]
    fn frequency_ordering_invariants_fail_closed() {
        // Single-stage profiles are representable.
        let single_stage = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                nominal_freq_hz: Some(50.0),
                uf2_hz: Some(48.0),
                uf1_hz: Some(48.0),
                of1_hz: Some(52.0),
                of2_hz: Some(52.0),
                fw_db_uf_hz: Some(2.0),
                fw_db_of_hz: Some(2.0),
                es_f_low_hz: Some(48.0),
                es_f_high_hz: Some(52.0),
                ..Default::default()
            }),
        };
        Der1547Controller::new(
            &single_stage,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("single-stage frequency thresholds are representable");

        let invalid = [
            // uf1 must not fall below uf2.
            (
                "inverted under-frequency thresholds",
                Der1547Overrides {
                    uf1_hz: Some(46.0),
                    ..fifty_hz_overrides()
                },
            ),
            // of2 must not fall below of1.
            (
                "inverted over-frequency thresholds",
                Der1547Overrides {
                    of2_hz: Some(51.0),
                    ..fifty_hz_overrides()
                },
            ),
            // nominal - fw_db_uf must stay at or above uf1.
            (
                "under-frequency deadband past uf1",
                Der1547Overrides {
                    fw_db_uf_hz: Some(2.0),
                    ..fifty_hz_overrides()
                },
            ),
            // nominal + fw_db_of must stay at or below of1.
            (
                "over-frequency deadband past of1",
                Der1547Overrides {
                    fw_db_of_hz: Some(2.0),
                    ..fifty_hz_overrides()
                },
            ),
            // The nominal must sit strictly inside the enter-service window.
            (
                "enter-service high bound at nominal",
                Der1547Overrides {
                    es_f_high_hz: Some(50.0),
                    ..fifty_hz_overrides()
                },
            ),
            (
                "enter-service low bound at nominal",
                Der1547Overrides {
                    es_f_low_hz: Some(50.0),
                    ..fifty_hz_overrides()
                },
            ),
            (
                "under-frequency trip at nominal",
                Der1547Overrides {
                    uf1_hz: Some(50.0),
                    ..fifty_hz_overrides()
                },
            ),
            (
                "over-frequency trip at nominal",
                Der1547Overrides {
                    of1_hz: Some(50.0),
                    ..fifty_hz_overrides()
                },
            ),
            (
                "enter-service low bound below uf1",
                Der1547Overrides {
                    es_f_low_hz: Some(48.0),
                    ..fifty_hz_overrides()
                },
            ),
            (
                "enter-service high bound above of1",
                Der1547Overrides {
                    es_f_high_hz: Some(51.5),
                    ..fifty_hz_overrides()
                },
            ),
        ];
        for (case, overrides) in invalid {
            let settings = Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: Some(overrides),
            };
            let err = Der1547Controller::new(
                &settings,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                50.0,
            )
            .expect_err(case);
            assert!(err.to_string().contains(OWNER), "{case}: {err}");
        }

        // Both ends of the nominal range are accepted with a coherent profile.
        for nominal in [40.0, 80.0] {
            let at_range_boundary = Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: Some(Der1547Overrides {
                    nominal_freq_hz: Some(nominal),
                    uf2_hz: Some(nominal - 3.5),
                    uf1_hz: Some(nominal - 1.5),
                    of1_hz: Some(nominal + 1.2),
                    of2_hz: Some(nominal + 2.0),
                    es_f_low_hz: Some(nominal - 0.5),
                    es_f_high_hz: Some(nominal + 0.1),
                    ..Default::default()
                }),
            };
            Der1547Controller::new(
                &at_range_boundary,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                nominal,
            )
            .expect("the nominal range includes its bounds");
        }

        // Just outside the range, or a non-finite nominal, fails closed.
        for nominal in [39.0, 80.1, 90.0, f64::NAN, f64::INFINITY] {
            let out_of_range = Der1547Settings {
                category: Some(Der1547Category::CatII),
                grid_code: None,
                overrides: Some(Der1547Overrides {
                    nominal_freq_hz: Some(nominal),
                    ..fifty_hz_overrides()
                }),
            };
            let err = Der1547Controller::new(
                &out_of_range,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                nominal,
            )
            .expect_err("a nominal outside [40, 80] Hz fails closed");
            assert!(
                err.to_string().contains("nominal_freq_hz"),
                "{nominal}: {err}"
            );
        }
    }

    /// A profile's nominal frequency must match the declared service's: a
    /// 60 Hz profile cannot attach to a 50 Hz service and vice versa, and the
    /// error names the owner, the profile's nominal, and the service field.
    #[test]
    fn a_profile_nominal_must_match_the_service_nominal() {
        let err = Der1547Controller::new(
            &cat2(),
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect_err("a 60 Hz profile cannot attach to a 50 Hz service");
        let message = err.to_string();
        assert!(message.contains(OWNER), "{message}");
        assert!(message.contains("60"), "{message}");
        assert!(
            message.contains("simulation.grid.frequency_hz"),
            "{message}"
        );

        let err = Der1547Controller::new(
            &fifty_hz_settings(),
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            60.0,
        )
        .expect_err("a 50 Hz profile cannot attach to a 60 Hz service");
        let message = err.to_string();
        assert!(message.contains("50"), "{message}");
        assert!(
            message.contains("simulation.grid.frequency_hz"),
            "{message}"
        );

        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = Der1547Controller::new(
                &cat2(),
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                non_finite,
            )
            .expect_err("non-finite service nominal frequency must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("simulation.grid.frequency_hz"),
                "{non_finite}: {message}"
            );
        }
    }

    // -- The named grid-code profiles. --

    /// The sixteen EN 50549-1 DSO interface-protection fields at a coherent
    /// set of thresholds: the ordering invariants hold and the profile's
    /// own droop band sits inside them.
    fn en50549_1_overrides() -> Der1547Overrides {
        Der1547Overrides {
            uv1_v: Some(0.85),
            uv1_s: Some(1.5),
            uv2_v: Some(0.50),
            uv2_s: Some(0.2),
            ov1_v: Some(1.15),
            ov1_s: Some(1.5),
            ov2_v: Some(1.20),
            ov2_s: Some(0.2),
            uf1_hz: Some(48.5),
            uf1_s: Some(1.5),
            uf2_hz: Some(47.5),
            uf2_s: Some(0.2),
            of1_hz: Some(51.5),
            of1_s: Some(1.5),
            of2_hz: Some(52.0),
            of2_s: Some(0.2),
            ..Default::default()
        }
    }

    /// The twenty-six core fields a `custom` profile declares.
    fn custom_overrides() -> Der1547Overrides {
        Der1547Overrides {
            nominal_freq_hz: Some(50.0),
            uv1_v: Some(0.70),
            uv1_s: Some(10.0),
            uv2_v: Some(0.45),
            uv2_s: Some(0.16),
            ov1_v: Some(1.10),
            ov1_s: Some(2.0),
            ov2_v: Some(1.20),
            ov2_s: Some(0.16),
            uf1_hz: Some(48.5),
            uf1_s: Some(300.0),
            uf2_hz: Some(46.5),
            uf2_s: Some(0.16),
            of1_hz: Some(51.2),
            of1_s: Some(300.0),
            of2_hz: Some(52.0),
            of2_s: Some(0.16),
            fw_db_of_hz: Some(0.20),
            fw_db_uf_hz: Some(0.20),
            fw_k_of: Some(0.05),
            fw_k_uf: Some(0.05),
            es_v_low_pu: Some(0.85),
            es_v_high_pu: Some(1.10),
            es_f_low_hz: Some(49.5),
            es_f_high_hz: Some(50.1),
            es_delay_s: Some(60.0),
            fw_of_ref: None,
        }
    }

    fn grid_settings(grid_code: GridCode, overrides: Option<Der1547Overrides>) -> Der1547Settings {
        Der1547Settings {
            category: None,
            grid_code: Some(grid_code),
            overrides,
        }
    }

    fn resolve(
        grid_code: GridCode,
        technology: Der1547Technology,
        overrides: Option<Der1547Overrides>,
    ) -> crate::Result<Der1547Tables> {
        grid_settings(grid_code, overrides).resolve_tables_for(technology, OWNER)
    }

    /// The legacy category serializes byte-for-byte; a `grid_code` is
    /// mutually exclusive with it; unknown fields fail closed.
    #[test]
    fn the_legacy_category_serializes_byte_for_byte_and_grid_code_is_exclusive() {
        let legacy = Der1547Settings::from_category(Der1547Category::CatII);
        assert_eq!(
            serde_json::to_string(&legacy).expect("serializable"),
            r#"{"category":"II"}"#
        );
        let decoded: Der1547Settings =
            serde_json::from_str(r#"{"category":"II"}"#).expect("decodable");
        assert_eq!(decoded, legacy);

        let named = Der1547Settings::from_grid_code(GridCode::AsNzs4777_2RegionA);
        assert_eq!(
            serde_json::to_string(&named).expect("serializable"),
            r#"{"grid_code":"as_nzs_4777_2_2020_a2_region_a"}"#
        );
        let decoded: Der1547Settings =
            serde_json::from_str(r#"{"grid_code":"en_50549_1"}"#).expect("decodable");
        assert_eq!(decoded.grid_code, Some(GridCode::En50549_1));

        let legacy_with_override = Der1547Settings {
            category: Some(Der1547Category::CatII),
            grid_code: None,
            overrides: Some(Der1547Overrides {
                uv1_s: Some(5.0),
                ..Default::default()
            }),
        };
        let serialized = serde_json::to_string(&legacy_with_override).expect("serializable");
        assert!(
            !serialized.contains("fw_of_ref"),
            "an unset new field must not change legacy override serialization: {serialized}"
        );

        // Exactly one of the two selectors.
        serde_json::from_str::<Der1547Settings>(r#"{"category":"II","grid_code":"custom"}"#)
            .expect_err("both selectors is an error");
        serde_json::from_str::<Der1547Settings>(r#"{"overrides":{}}"#)
            .expect_err("neither selector is an error");
        // Unknown fields fail closed.
        serde_json::from_str::<Der1547Settings>(r#"{"category":"II","bogus":1}"#)
            .expect_err("an unknown field is an error");
    }

    /// Each named profile resolves to its primary-source tables, and the
    /// IEEE named profiles resolve to the same tables as the legacy
    /// categories.
    #[test]
    fn named_grid_code_profiles_pin_their_tables() {
        let legacy = Der1547Settings::from_category(Der1547Category::CatII)
            .resolve_tables(OWNER)
            .expect("legacy tables");
        let named = resolve(
            GridCode::Ieee1547CatII,
            Der1547Technology::NonSynchronous,
            None,
        )
        .expect("named tables");
        assert_eq!(named, legacy);

        let t = resolve(
            GridCode::En50549_1,
            Der1547Technology::NonSynchronous,
            Some(en50549_1_overrides()),
        )
        .expect("EN 50549-1 tables");
        assert_eq!(t.nominal_freq_hz, 50.0);
        assert_eq!(t.fw_db_of, 0.20);
        assert_eq!(t.fw_k_of, 0.05);
        assert_eq!(t.fw_of_ref, DroopPowerReference::FrozenPower);
        assert_eq!(t.frequency_response, FrequencyResponseKind::Generic);
        assert_eq!(t.es_f_low, 49.5);
        assert_eq!(t.es_f_high, 50.2);
        assert_eq!(t.es_delay_s, 60.0);

        let t = resolve(
            GridCode::AsNzs4777_2RegionA,
            Der1547Technology::NonSynchronous,
            None,
        )
        .expect("AS/NZS tables");
        assert_eq!(t.nominal_freq_hz, 50.0);
        assert_eq!(t.uv2.threshold, 70.0 / 230.0);
        assert_eq!(t.uv2.clearing_s, 2.0);
        assert_eq!(t.uv1.threshold, 180.0 / 230.0);
        assert_eq!(t.uv1.clearing_s, 11.0);
        assert_eq!(t.ov1.threshold, 265.0 / 230.0);
        assert_eq!(t.ov1.clearing_s, 2.0);
        assert_eq!(t.ov2.threshold, 275.0 / 230.0);
        assert_eq!(t.ov2.clearing_s, 0.2);
        assert_eq!(t.uf1.threshold, 47.0);
        assert_eq!(t.uf1.clearing_s, 2.0);
        assert_eq!(t.of1.threshold, 52.0);
        assert_eq!(t.of1.clearing_s, 0.2);
        assert_eq!(t.frequency_response, FrequencyResponseKind::AsNzsGeneration);
        let storage = resolve(
            GridCode::AsNzs4777_2RegionA,
            Der1547Technology::EnergyStorage,
            None,
        )
        .expect("AS/NZS storage tables");
        assert_eq!(
            storage.frequency_response,
            FrequencyResponseKind::AsNzsStorage
        );

        let t = resolve(GridCode::Iec61727, Der1547Technology::NonSynchronous, None)
            .expect("IEC 61727 tables");
        assert_eq!(t.nominal_freq_hz, 50.0);
        assert_eq!(t.uv2.threshold, 0.50);
        assert_eq!(t.uv2.clearing_s, 0.1);
        assert_eq!(t.uv1.threshold, 0.85);
        assert_eq!(t.ov1.threshold, 1.10);
        assert_eq!(t.ov2.threshold, 1.35);
        assert_eq!(t.uf1.threshold, 49.0);
        assert_eq!(t.uf2.threshold, 49.0);
        assert_eq!(t.of1.threshold, 51.0);
        assert_eq!(t.of2.threshold, 51.0);
        assert_eq!(t.frequency_response, FrequencyResponseKind::Disabled);
    }

    /// EN 50549-1 has no built-in interface protection: an incomplete
    /// profile fails in one error naming every absent field.
    #[test]
    fn en50549_1_requires_every_interface_protection_field() {
        let err = resolve(GridCode::En50549_1, Der1547Technology::NonSynchronous, None)
            .expect_err("an incomplete EN 50549-1 profile fails closed");
        let message = err.to_string();
        for field in [
            "uv1_v", "uv1_s", "uv2_v", "uv2_s", "ov1_v", "ov1_s", "ov2_v", "ov2_s", "uf1_hz",
            "uf1_s", "uf2_hz", "uf2_s", "of1_hz", "of1_s", "of2_hz", "of2_s",
        ] {
            assert!(
                message.contains(field),
                "the error must name {field}: {message}"
            );
        }

        resolve(
            GridCode::En50549_1,
            Der1547Technology::NonSynchronous,
            Some(en50549_1_overrides()),
        )
        .expect("a complete EN 50549-1 profile resolves");

        // Only the fields still missing are named.
        let mut o = en50549_1_overrides();
        o.of2_s = None;
        let err = resolve(
            GridCode::En50549_1,
            Der1547Technology::NonSynchronous,
            Some(o),
        )
        .expect_err("the one missing field fails closed");
        let message = err.to_string();
        assert!(message.contains("of2_s"), "{message}");
        assert!(!message.contains("of1_s"), "{message}");
    }

    /// `custom` requires all twenty-six core fields and defaults `fw_of_ref`
    /// to `RatedPower`.
    #[test]
    fn custom_requires_every_core_field() {
        let err = resolve(GridCode::Custom, Der1547Technology::NonSynchronous, None)
            .expect_err("an incomplete custom profile fails closed");
        let message = err.to_string();
        for field in [
            "nominal_freq_hz",
            "uv1_v",
            "uv1_s",
            "uv2_v",
            "uv2_s",
            "ov1_v",
            "ov1_s",
            "ov2_v",
            "ov2_s",
            "uf1_hz",
            "uf1_s",
            "uf2_hz",
            "uf2_s",
            "of1_hz",
            "of1_s",
            "of2_hz",
            "of2_s",
            "fw_db_of_hz",
            "fw_db_uf_hz",
            "fw_k_of",
            "fw_k_uf",
            "es_v_low_pu",
            "es_v_high_pu",
            "es_f_low_hz",
            "es_f_high_hz",
            "es_delay_s",
        ] {
            assert!(
                message.contains(field),
                "the error must name {field}: {message}"
            );
        }

        let t = resolve(
            GridCode::Custom,
            Der1547Technology::NonSynchronous,
            Some(custom_overrides()),
        )
        .expect("a complete custom profile resolves");
        assert_eq!(t.frequency_response, FrequencyResponseKind::Generic);
        assert_eq!(t.fw_of_ref, DroopPowerReference::RatedPower);
    }

    /// IEC 61727 is PV-only and has no frequency-Watt function, so storage
    /// and the frequency-Watt overrides fail closed.
    #[test]
    fn iec61727_is_pv_only_and_rejects_frequency_watt_overrides() {
        let err = resolve(GridCode::Iec61727, Der1547Technology::EnergyStorage, None)
            .expect_err("IEC 61727 cannot govern storage");
        assert!(err.to_string().contains("iec_61727"), "{err}");

        let o = Der1547Overrides {
            fw_k_of: Some(0.05),
            ..Default::default()
        };
        let err = resolve(
            GridCode::Iec61727,
            Der1547Technology::NonSynchronous,
            Some(o),
        )
        .expect_err("a frequency-Watt parameter is rejected");
        assert!(err.to_string().contains("fw_k_of"), "{err}");

        let o = Der1547Overrides {
            fw_of_ref: Some(DroopPowerReference::FrozenPower),
            ..Default::default()
        };
        let err = resolve(
            GridCode::Iec61727,
            Der1547Technology::NonSynchronous,
            Some(o),
        )
        .expect_err("fw_of_ref is rejected");
        assert!(err.to_string().contains("fw_of_ref"), "{err}");
    }

    /// AS/NZS 4777.2's response points are fixed by the profile, so generic
    /// frequency-Watt overrides are rejected rather than silently ignored.
    #[test]
    fn as_nzs_rejects_generic_frequency_watt_overrides() {
        let overrides = Der1547Overrides {
            fw_db_of_hz: Some(0.2),
            fw_db_uf_hz: Some(0.2),
            fw_k_of: Some(0.05),
            fw_k_uf: Some(0.05),
            fw_of_ref: Some(DroopPowerReference::FrozenPower),
            ..Default::default()
        };
        let err = resolve(
            GridCode::AsNzs4777_2RegionA,
            Der1547Technology::NonSynchronous,
            Some(overrides),
        )
        .expect_err("generic frequency-Watt overrides fail closed");
        let message = err.to_string();
        for field in [
            "fw_db_of_hz",
            "fw_db_uf_hz",
            "fw_k_of",
            "fw_k_uf",
            "fw_of_ref",
        ] {
            assert!(message.contains(field), "missing {field}: {message}");
        }
    }

    /// A named profile pins its nominal frequency; a non-standard service
    /// frequency belongs to `custom`.
    #[test]
    fn named_profiles_reject_the_pinned_nominal_override() {
        for code in [
            GridCode::Ieee1547CatII,
            GridCode::En50549_1,
            GridCode::AsNzs4777_2RegionA,
            GridCode::Iec61727,
        ] {
            let o = Der1547Overrides {
                nominal_freq_hz: Some(50.0),
                ..Default::default()
            };
            let err = resolve(code, Der1547Technology::NonSynchronous, Some(o))
                .expect_err("the pinned nominal override is rejected");
            assert!(
                err.to_string().contains("nominal_freq_hz"),
                "{code:?}: {err}"
            );
        }
    }

    /// EN 50549-1's LFSM-O reference is the frozen pre-disturbance output
    /// (`P_M`) for a non-synchronous generator, so a 3 kW output of a 5 kW
    /// inverter droops to 2,940 W / 2,400 W / 1,560 W at 50.25 / 50.70 /
    /// 51.40 Hz.
    #[test]
    fn en50549_1_droop_matches_the_standard() {
        let settings = grid_settings(GridCode::En50549_1, Some(en50549_1_overrides()));
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let _ = one_step(&mut ctrl, 1.0, 50.0, 900.0, 3000.0);
        for (f, expected) in [(50.25, 2940.0), (50.70, 2400.0), (51.40, 1560.0)] {
            let out = one_step(&mut ctrl, 1.0, f, 900.0, 3000.0);
            assert!(!out.tripped, "no trip point fires at {f} Hz");
            assert!(
                (out.p_ref_w - expected).abs() < 1e-9,
                "at {f} Hz the frozen-power ramp must reach {expected} W, got {}",
                out.p_ref_w
            );
        }
    }

    /// EN 50549-1's LFSM-O reference is `RatedPower` (`P_max`) for an
    /// energy-storage inverter, so the same 3 kW output droops by the full
    /// per-unit delta.
    #[test]
    fn en50549_1_storage_uses_rated_power_for_the_over_frequency_reference() {
        let settings = grid_settings(GridCode::En50549_1, Some(en50549_1_overrides()));
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::EnergyStorage,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let _ = ctrl
            .step(1.0, 50.0, 900.0, true, 3000.0, 3000.0, -2000.0)
            .expect("valid step");
        let out = ctrl
            .step(1.0, 50.25, 900.0, true, 3000.0, 3000.0, -2000.0)
            .expect("valid step");
        assert!(
            (out.p_ref_w - 2900.0).abs() < 1e-9,
            "the rated-power ramp must reach 2900 W, got {}",
            out.p_ref_w
        );
    }

    /// AS/NZS 4777.2 generation: the under-frequency ramp interpolates the
    /// pre-disturbance output toward `P_max` at 48 Hz (clause 4.5.3.2.1);
    /// the over-frequency ramp scales it toward zero at 52 Hz (clause
    /// 4.5.3.3.1).
    #[test]
    fn as_nzs_generation_droop_matches_the_standard() {
        let settings = grid_settings(GridCode::AsNzs4777_2RegionA, None);
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        // 0.6 pu at 49.25 Hz: 0.6 + (1.0 - 0.6) x (49.75 - 49.25)/(49.75 - 48.0).
        let out = ctrl
            .step(1.0, 49.25, 900.0, true, 3000.0, 5000.0, 0.0)
            .expect("valid step");
        let expected_pu = 0.6 + 0.4 * (0.5 / 1.75);
        assert!(
            (out.p_ref_w - expected_pu * 5000.0).abs() < 1e-9,
            "at 49.25 Hz the generation ramp must reach {expected_pu} pu, got {}",
            out.p_ref_w
        );

        // 0.8 pu at 51.125 Hz: 0.8 x (52.0 - 51.125)/(52.0 - 50.25) = 0.4 pu.
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let out = ctrl
            .step(1.0, 51.125, 900.0, true, 4000.0, 4000.0, 0.0)
            .expect("valid step");
        assert!(
            (out.p_ref_w - 2000.0).abs() < 1e-9,
            "at 51.125 Hz the generation ramp must reach 2000 W, got {}",
            out.p_ref_w
        );
    }

    /// AS/NZS 4777.2 storage: a charging pack curtails to zero at 49.0 Hz, a
    /// discharging pack curtails to zero at 50.75 Hz, a charging pack
    /// preserves its rate through the discharge stage, and the stage-2 ramp
    /// reaches the configured charge floor at 52.0 Hz.
    #[test]
    fn as_nzs_storage_curtails_charge_discharge_and_ramps_to_the_floor() {
        let settings = grid_settings(GridCode::AsNzs4777_2RegionA, None);
        let make = || {
            Der1547Controller::new(
                &settings,
                Der1547Technology::EnergyStorage,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("valid controller")
        };

        // Charging (-2 kW) under-frequency: charge curtails to zero at 49.0 Hz.
        let mut ctrl = make();
        let out = ctrl
            .step(1.0, 49.0, 900.0, true, -2000.0, 0.0, -2000.0)
            .expect("valid step");
        assert_eq!(out.p_ref_w, 0.0, "charge curtails to zero at f_stop-ch");

        // Discharging (+2 kW) over-frequency: discharge curtails to zero at
        // 50.75 Hz.
        let mut ctrl = make();
        let out = ctrl
            .step(1.0, 50.75, 900.0, true, 2000.0, 2000.0, -2000.0)
            .expect("valid step");
        assert_eq!(
            out.p_ref_w, 0.0,
            "discharge curtails to zero at f_transition"
        );

        // A pack already charging preserves its rate through the discharge
        // stage.
        let mut ctrl = make();
        let out = ctrl
            .step(1.0, 50.5, 900.0, true, -2000.0, 0.0, -2000.0)
            .expect("valid step");
        assert!(
            (out.p_ref_w + 2000.0).abs() < 1e-9,
            "a charging pack preserves its rate, got {}",
            out.p_ref_w
        );

        // The stage-2 ramp reaches the configured charge floor at 52.0 Hz.
        let mut ctrl = make();
        let out = ctrl
            .step(1.0, 52.0, 900.0, true, 2000.0, 2000.0, -2000.0)
            .expect("valid step");
        assert!(
            (out.p_ref_w + 2000.0).abs() < 1e-9,
            "the charge ramp must reach the floor, got {}",
            out.p_ref_w
        );

        // A pack already charging starts stage 2 from that preserved rate:
        // -0.4 pu plus 60% of the remaining ramp to the -1.0 pu floor.
        let mut ctrl = make();
        let out = ctrl
            .step(1.0, 51.5, 60.0, true, -2000.0, 0.0, -5000.0)
            .expect("valid step");
        assert!(
            (out.p_ref_w + 3800.0).abs() < 1e-9,
            "the charging ramp stays continuous at the transition, got {}",
            out.p_ref_w
        );
    }

    /// The charge-leg seam preserves IEEE charge behavior and governs the
    /// EN 50549-1, custom, and AS/NZS storage profiles. The shared
    /// pre-disturbance latch survives a leg change, and an outage resets it.
    #[test]
    fn der1547_charge_leg_seam_preserves_ieee_and_governs_storage_profiles() {
        // A generation profile does not govern the charge leg: the seam
        // returns the model's own charge and clears the latch.
        let mut ctrl = controller(&cat2(), 5000.0);
        assert!(!ctrl.governs_charge());
        let unchanged = ctrl.droop_charge_reference_w(61.5, true, -3000.0, -5000.0);
        assert_eq!(
            unchanged, -3000.0,
            "the generation profile leaves the charge bitwise"
        );

        let settings = grid_settings(GridCode::AsNzs4777_2RegionA, None);
        let storage = || {
            Der1547Controller::new(
                &settings,
                Der1547Technology::EnergyStorage,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("valid controller")
        };
        let mut ctrl = storage();
        assert!(ctrl.governs_charge());

        // At f_stop-ch the charge curtails to zero.
        let curtailed = ctrl.droop_charge_reference_w(49.0, true, -3000.0, -5000.0);
        assert_eq!(curtailed, 0.0, "the charge curtails to zero at f_stop-ch");

        // Halfway from f_stop-ch to f_LLCO half the charge remains.
        let mut ctrl = storage();
        let half = ctrl.droop_charge_reference_w(49.375, true, -3000.0, -5000.0);
        assert!(
            (half + 1500.0).abs() < 1e-9,
            "halfway to f_LLCO half the charge remains, got {half}"
        );

        // Above the transition the ramp continues from the preserved charge.
        let mut ctrl = storage();
        let absorbed = ctrl.droop_charge_reference_w(51.5, true, -2000.0, -5000.0);
        assert!(
            (absorbed + 3800.0).abs() < 1e-9,
            "the over-frequency ramp continues from the preserved charge, got {absorbed}"
        );

        // A leg change inside an excursion does not re-anchor: the charge
        // step latches -0.4 pu, and the export step ramps from it.
        let mut ctrl = storage();
        let _ = ctrl.droop_charge_reference_w(49.5, true, -2000.0, -5000.0);
        let export = ctrl
            .step(1.0, 51.5, 60.0, true, 0.0, 5000.0, -5000.0)
            .expect("valid step");
        assert!(
            (export.p_ref_w + 3800.0).abs() < 1e-9,
            "the export leg ramps from the charge step's anchor, got {}",
            export.p_ref_w
        );

        // EN 50549-1 and custom storage share the Generic charge response.
        // At 50.70 Hz the rated-power ramp adds 0.2 pu to a -0.6 pu charge.
        for settings in [
            grid_settings(GridCode::En50549_1, Some(en50549_1_overrides())),
            grid_settings(GridCode::Custom, Some(custom_overrides())),
        ] {
            let mut ctrl = Der1547Controller::new(
                &settings,
                Der1547Technology::EnergyStorage,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("valid storage controller");
            assert!(ctrl.governs_charge());
            let charge = ctrl.droop_charge_reference_w(50.70, true, -3000.0, -5000.0);
            assert!(
                (charge + 4000.0).abs() < 1e-9,
                "the Generic storage response governs charge, got {charge}"
            );
        }

        // A utility-outage step resets the latch: the charge leg rides the
        // model's own output.
        let mut ctrl = storage();
        let outage = ctrl.droop_charge_reference_w(49.0, false, -3000.0, -5000.0);
        assert_eq!(outage, -3000.0, "no grid-support response off a dead grid");
        let export = ctrl
            .step(1.0, 49.0, 60.0, true, 3000.0, 5000.0, -5000.0)
            .expect("valid step");
        // With the latch cleared, the export step re-anchors at its own
        // 0.6 pu output and ramps up: 0.6 + 0.4 x (0.75/1.75) pu.
        let expected_pu = 0.6 + 0.4 * (0.75 / 1.75);
        assert!(
            (export.p_ref_w - expected_pu * 5000.0).abs() < 1e-9,
            "the outage reset left no stale anchor, got {}",
            export.p_ref_w
        );
    }

    /// IEC 61727 has no frequency-Watt function: excursions inside its
    /// trip limits leave the requested power unchanged in both directions.
    #[test]
    fn iec61727_disables_frequency_watt_response() {
        let settings = grid_settings(GridCode::Iec61727, None);
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");

        for f_hz in [49.5, 50.5] {
            let out = ctrl
                .step(1.0, f_hz, 60.0, true, 3000.0, 5000.0, 0.0)
                .expect("valid step");
            assert!(!out.tripped);
            assert_eq!(
                out.p_ref_w, 3000.0,
                "no frequency-Watt response at {f_hz} Hz"
            );
            assert_eq!(out.fw_adj_pu, 0.0);
            assert_eq!(ctrl.state().fw_p_pre_pu, None);
        }
    }

    /// A single-stage profile (identical stage-1 and stage-2 thresholds)
    /// reports the stage-1 label, never stage 2.
    #[test]
    fn single_stage_profiles_report_stage_one_trip_labels() {
        let settings = grid_settings(GridCode::AsNzs4777_2RegionA, None);
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let out = ctrl
            .step(1.0, 46.5, 900.0, true, 3000.0, 3000.0, 0.0)
            .expect("valid step");
        assert!(out.tripped);
        assert_eq!(
            out.trip_reason,
            trip_reason::UF1,
            "a single-stage under-frequency profile reports UF1"
        );
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let out = ctrl
            .step(1.0, 52.5, 900.0, true, 3000.0, 3000.0, 0.0)
            .expect("valid step");
        assert_eq!(out.trip_reason, trip_reason::OF1);

        let settings = grid_settings(GridCode::Iec61727, None);
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let out = ctrl
            .step(1.0, 48.5, 900.0, true, 3000.0, 3000.0, 0.0)
            .expect("valid step");
        assert_eq!(out.trip_reason, trip_reason::UF1);

        // A custom profile whose voltage stages are identical reports UV1
        // and OV1, not the deeper stage's label.
        let mut o = custom_overrides();
        o.uv2_v = o.uv1_v;
        o.uv2_s = o.uv1_s;
        o.ov2_v = o.ov1_v;
        o.ov2_s = o.ov1_s;
        let settings = grid_settings(GridCode::Custom, Some(o));
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let sag = ctrl
            .step(0.4, 50.0, 900.0, true, 3000.0, 3000.0, 0.0)
            .expect("valid step");
        assert_eq!(sag.trip_reason, trip_reason::UV1);
        let mut ctrl = Der1547Controller::new(
            &settings,
            Der1547Technology::NonSynchronous,
            5000.0,
            OWNER,
            50.0,
        )
        .expect("valid controller");
        let swell = ctrl
            .step(1.5, 50.0, 900.0, true, 3000.0, 3000.0, 0.0)
            .expect("valid step");
        assert_eq!(swell.trip_reason, trip_reason::OV1);
    }

    /// Overriding `uf1_s` or `of1_s` on single-stage AS/NZS 4777.2 and
    /// IEC 61727 profiles governs the actual clearing delay and preserves the
    /// stage-1 trip label (`UF1`/`OF1`) rather than tripping early on an
    /// untouched stage-2 default.
    #[test]
    fn single_stage_frequency_clearing_time_overrides_govern_delay_and_labels() {
        let cases = [
            (GridCode::AsNzs4777_2RegionA, 46.5, 52.5, 46.5, 52.5),
            (GridCode::Iec61727, 48.5, 51.5, 48.5, 51.5),
        ];
        for (
            grid_code,
            uf_disturbance_hz,
            of_disturbance_hz,
            uf_thresh_override,
            of_thresh_override,
        ) in cases
        {
            // Under-frequency clearing-time override: must ride 4 s and trip on
            // the 5th 1 s step with UF1.
            let uf_settings = grid_settings(
                grid_code,
                Some(Der1547Overrides {
                    uf1_s: Some(5.0),
                    ..Default::default()
                }),
            );
            let mut uf_ctrl = Der1547Controller::new(
                &uf_settings,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("uf1_s override resolves");
            assert_eq!(uf_ctrl.tables().uf1, uf_ctrl.tables().uf2);
            for step in 1..=4 {
                let out = one_step(&mut uf_ctrl, 1.0, uf_disturbance_hz, 1.0, 3000.0);
                assert!(
                    !out.tripped,
                    "{grid_code:?} UF1 step {step}: must ride inside 5 s window"
                );
                assert_eq!(out.ride_through_s, step as f64);
            }
            let uf_trip = one_step(&mut uf_ctrl, 1.0, uf_disturbance_hz, 1.0, 3000.0);
            assert!(uf_trip.tripped, "{grid_code:?}: must trip at 5 s");
            assert_eq!(uf_trip.trip_reason, trip_reason::UF1);
            assert_eq!(uf_trip.ride_through_s, 5.0);

            // Over-frequency clearing-time override: must ride 4 s and trip on
            // the 5th 1 s step with OF1.
            let of_settings = grid_settings(
                grid_code,
                Some(Der1547Overrides {
                    of1_s: Some(5.0),
                    ..Default::default()
                }),
            );
            let mut of_ctrl = Der1547Controller::new(
                &of_settings,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("of1_s override resolves");
            assert_eq!(of_ctrl.tables().of1, of_ctrl.tables().of2);
            for step in 1..=4 {
                let out = one_step(&mut of_ctrl, 1.0, of_disturbance_hz, 1.0, 3000.0);
                assert!(
                    !out.tripped,
                    "{grid_code:?} OF1 step {step}: must ride inside 5 s window"
                );
                assert_eq!(out.ride_through_s, step as f64);
            }
            let of_trip = one_step(&mut of_ctrl, 1.0, of_disturbance_hz, 1.0, 3000.0);
            assert!(of_trip.tripped, "{grid_code:?}: must trip at 5 s");
            assert_eq!(of_trip.trip_reason, trip_reason::OF1);
            assert_eq!(of_trip.ride_through_s, 5.0);

            // Widening single-stage frequency thresholds via stage-1 overrides
            // keeps stage 2 coupled and reports stage-1 labels.
            let thresh_settings = grid_settings(
                grid_code,
                Some(Der1547Overrides {
                    uf1_hz: Some(uf_thresh_override),
                    of1_hz: Some(of_thresh_override),
                    ..Default::default()
                }),
            );
            let mut thresh_ctrl = Der1547Controller::new(
                &thresh_settings,
                Der1547Technology::NonSynchronous,
                5000.0,
                OWNER,
                50.0,
            )
            .expect("widened stage-1 frequency thresholds resolve");
            assert_eq!(thresh_ctrl.tables().uf1, thresh_ctrl.tables().uf2);
            assert_eq!(thresh_ctrl.tables().of1, thresh_ctrl.tables().of2);
            let ride = one_step(&mut thresh_ctrl, 1.0, uf_thresh_override, 900.0, 3000.0);
            assert!(
                !ride.tripped,
                "{grid_code:?}: exactly at overridden uf1_hz must not trip"
            );
            let trip = one_step(
                &mut thresh_ctrl,
                1.0,
                uf_thresh_override - 0.1,
                900.0,
                3000.0,
            );
            assert!(trip.tripped);
            assert_eq!(trip.trip_reason, trip_reason::UF1);
        }
    }

    /// Single-stage AS/NZS 4777.2 and IEC 61727 profiles reject stage-2
    /// frequency overrides (`uf2_hz`, `uf2_s`, `of2_hz`, `of2_s`) fail-closed,
    /// naming every supplied field.
    #[test]
    fn single_stage_profiles_reject_stage_two_frequency_overrides() {
        for grid_code in [GridCode::AsNzs4777_2RegionA, GridCode::Iec61727] {
            let overrides = Der1547Overrides {
                uf2_hz: Some(46.0),
                uf2_s: Some(0.5),
                of2_hz: Some(53.0),
                of2_s: Some(0.5),
                ..Default::default()
            };
            let err = resolve(
                grid_code,
                Der1547Technology::NonSynchronous,
                Some(overrides),
            )
            .expect_err("stage-2 frequency overrides must fail closed on single-stage preset");
            let message = err.to_string();
            for field in ["uf2_hz", "uf2_s", "of2_hz", "of2_s"] {
                assert!(
                    message.contains(field),
                    "{grid_code:?}: missing {field} in error: {message}"
                );
            }
        }
    }
}
