//! The residential electrical service: the phase topology, nominal
//! voltages and interconnection rules of the utility service a dwelling is
//! connected to.
//!
//! [`ElectricalService`] is the shared contract between the grid
//! configuration (which declares it), the equipment initialisation seam
//! (which hands it to each equipment item) and service-aware sizing (which
//! reads its ampacity rules). The nominal frequency is deliberately absent:
//! the grid configuration's `frequency_hz` stays the single source of truth
//! for that, so a service can never disagree with the grid it is connected
//! to.
//!
//! The classification axes are independent because a premise can combine
//! them: `120/240 V` split phase is a North American service, `230 V`
//! single phase and `230/400 V` three-phase wye are IEC services, and a
//! service's busbar interconnection rule is a separate choice (a
//! supply-side connection is rated differently from a load-side backfeed).

use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::HaresError;

/// The narrowest nominal line-to-neutral service voltage accepted, in volts.
const MIN_SERVICE_VOLTAGE_V: f64 = 50.0;

/// The widest nominal line-to-neutral service voltage accepted, in volts.
const MAX_SERVICE_VOLTAGE_V: f64 = 1000.0;

/// The phase topology of a service: how many current-carrying conductors
/// the utility delivers and how the line-to-neutral and line-to-line
/// voltages relate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServicePhase {
    /// Two line conductors and a neutral, 180 degrees apart (North American
    /// `120/240 V`): the line-to-line voltage is twice the line-to-neutral.
    #[default]
    SplitPhase,
    /// One line conductor and a neutral (IEC `230 V`): there is no
    /// line-to-line voltage.
    SinglePhase,
    /// Three line conductors and a neutral (IEC `230/400 V`): the
    /// line-to-line voltage is `sqrt(3)` times the line-to-neutral.
    ThreePhaseWye,
}

/// The jurisdiction whose installation rules the service follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElectricalStandard {
    /// North American practice (NFPA 70, National Electrical Code).
    Nec,
    /// International practice (IEC 60364 and its national adoptions).
    Iec,
}

/// How a distributed generation source may interconnect at the service.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusbarRule {
    /// NEC 2023 Art. 705.12(B)(2): `1.25 * I_inv + I_main <= 1.20 * I_bus`.
    Nec120PercentOppositeEnds,
    /// Supply-side / service-head rated interconnection:
    /// `I_inv <= min(I_main, I_bus)`.
    #[default]
    ServiceRated,
    /// Load-side design-basis-office summation (BS 7671 Reg. 551.7.2(v) /
    /// IEC 61439-3:2024 Annex CC): `I_inv <= max(I_bus - I_main, 0)`.
    /// Requires both busbar and main ratings.
    IecLoadSideSummation,
}

/// The standard breaker and busbar rating series a service's ampacity is
/// rounded up to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmpacityStandard {
    /// Representative NEC residential main panel ratings:
    /// `[100, 125, 150, 200, 225, 400] A`.
    NecResidential,
    /// The full IEC 60898-1 Cl. 5.3.2 preferred series:
    /// `[6, 8, 10, 13, 16, 20, 25, 32, 40, 50, 63, 80, 100, 125] A`.
    Iec60898_1,
}

impl AmpacityStandard {
    /// The standard's ratings in amperes, ascending.
    #[must_use]
    pub fn ratings(self) -> &'static [u32] {
        match self {
            Self::NecResidential => &[100, 125, 150, 200, 225, 400],
            Self::Iec60898_1 => &[6, 8, 10, 13, 16, 20, 25, 32, 40, 50, 63, 80, 100, 125],
        }
    }
}

/// The named service presets, in the order the error message lists them.
const PRESETS: [(&str, ElectricalService); 4] = [
    (
        "north_america_split_phase",
        ElectricalService {
            phase: ServicePhase::SplitPhase,
            line_to_neutral_v: 120.0,
            line_to_line_v: Some(240.0),
            standard: ElectricalStandard::Nec,
            busbar_rule: BusbarRule::Nec120PercentOppositeEnds,
            main_breaker_a: None,
            busbar_rating_a: None,
        },
    ),
    (
        "north_america_three_phase_208v",
        ElectricalService {
            phase: ServicePhase::ThreePhaseWye,
            line_to_neutral_v: 120.0,
            line_to_line_v: Some(208.0),
            standard: ElectricalStandard::Nec,
            busbar_rule: BusbarRule::Nec120PercentOppositeEnds,
            main_breaker_a: None,
            busbar_rating_a: None,
        },
    ),
    (
        "iec_single_phase_230v",
        ElectricalService {
            phase: ServicePhase::SinglePhase,
            line_to_neutral_v: 230.0,
            line_to_line_v: None,
            standard: ElectricalStandard::Iec,
            busbar_rule: BusbarRule::ServiceRated,
            main_breaker_a: None,
            busbar_rating_a: None,
        },
    ),
    (
        "iec_three_phase_400v",
        ElectricalService {
            phase: ServicePhase::ThreePhaseWye,
            line_to_neutral_v: 230.0,
            line_to_line_v: Some(400.0),
            standard: ElectricalStandard::Iec,
            busbar_rule: BusbarRule::ServiceRated,
            main_breaker_a: None,
            busbar_rating_a: None,
        },
    ),
];

/// A residential electrical service: its phase topology, nominal
/// line-to-neutral and line-to-line voltages, installation standard,
/// busbar interconnection rule and the declared ampacities.
///
/// Deserialises from either a named preset string or an explicit table
/// (see [`Self::from_preset`] for the presets). An explicit table requires
/// `standard` and `line_to_neutral_v`; `phase` defaults to
/// [`ServicePhase::SplitPhase`] and `busbar_rule` to
/// [`BusbarRule::ServiceRated`], because explicit voltages never imply a
/// jurisdiction or a 120% busbar allowance. Unknown keys fail closed.
///
/// Serialises back to its preset string when the value matches a preset
/// exactly, and to the explicit table otherwise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ElectricalService {
    /// The service's phase topology.
    pub phase: ServicePhase,
    /// Nominal line-to-neutral voltage in volts (IEC 60038 Table 1 lower value:
    /// e.g. 120 V, 230 V).
    pub line_to_neutral_v: f64,
    /// Nominal line-to-line voltage in volts: `None` for a two-wire
    /// [`ServicePhase::SinglePhase`] service, otherwise `Some`.
    pub line_to_line_v: Option<f64>,
    /// The installation standard the service follows.
    pub standard: ElectricalStandard,
    /// The interconnection rule a distributed source must satisfy.
    pub busbar_rule: BusbarRule,
    /// The main service breaker rating in amperes, when declared.
    pub main_breaker_a: Option<u32>,
    /// The busbar (panelboard) rating in amperes, when declared.
    pub busbar_rating_a: Option<u32>,
}

impl ElectricalService {
    /// The default North American `120/240 V` split-phase service.
    #[must_use]
    pub fn north_america_split_phase() -> Self {
        Self::from_preset("north_america_split_phase")
            .expect("the split-phase preset is a compile-time table row")
    }

    /// The North American `120/208 V` three-phase wye service.
    #[must_use]
    pub fn north_america_three_phase_208v() -> Self {
        Self::from_preset("north_america_three_phase_208v")
            .expect("the 208 V preset is a compile-time table row")
    }

    /// The IEC `230 V` single-phase service.
    #[must_use]
    pub fn iec_single_phase_230v() -> Self {
        Self::from_preset("iec_single_phase_230v")
            .expect("the single-phase preset is a compile-time table row")
    }

    /// The IEC `230/400 V` three-phase wye service.
    #[must_use]
    pub fn iec_three_phase_400v() -> Self {
        Self::from_preset("iec_three_phase_400v")
            .expect("the three-phase preset is a compile-time table row")
    }

    /// The named preset with this identifier, or `None` when the name is
    /// not one of the four published presets.
    #[must_use]
    pub fn from_preset(name: &str) -> Option<Self> {
        PRESETS
            .iter()
            .find(|(preset_name, _)| *preset_name == name)
            .map(|(_, service)| *service)
    }

    /// The preset name this service matches exactly, or `None` when it
    /// carries voltages or ratings no preset fixes.
    #[must_use]
    pub fn preset_name(&self) -> Option<&'static str> {
        PRESETS
            .iter()
            .find(|(_, preset)| preset == self)
            .map(|(name, _)| *name)
    }

    /// The unity-power-factor voltage that converts active power in watts to
    /// phase current in amperes: `I = P / V`.
    ///
    /// The balanced three-phase convention is the only one used, and
    /// non-unity power factor is never inferred silently. The value is
    /// `line_to_line_v` for split phase (`240 V`), `line_to_neutral_v` for
    /// single phase (`230 V`), and `sqrt(3) * line_to_line_v` for
    /// three-phase wye (`692.82... V` at `400 V`).
    ///
    /// Validate the service first: on a service whose `line_to_line_v` is
    /// absent where the phase requires it, this falls back to the voltage
    /// the phase's own definition implies.
    #[must_use]
    pub fn power_voltage_factor_v(&self) -> f64 {
        match self.phase {
            ServicePhase::SplitPhase => self.line_to_line_v.unwrap_or(2.0 * self.line_to_neutral_v),
            ServicePhase::SinglePhase => self.line_to_neutral_v,
            ServicePhase::ThreePhaseWye => {
                let line_to_line = self
                    .line_to_line_v
                    .unwrap_or_else(|| 3.0_f64.sqrt() * self.line_to_neutral_v);
                3.0_f64.sqrt() * line_to_line
            }
        }
    }

    /// The service's instantaneous nominal apparent-power capacity at the
    /// given per-unit grid voltage, in volt-amperes:
    /// `main_breaker_a * power_voltage_factor_v() * voltage_pu`.
    ///
    /// The reference is 100% of the declared main breaker rating. NEC 2023
    /// (Articles 100, 210.20(A), 215.2(A)(1), 215.3 and 230.42(A)(1)) and
    /// UL 489 apply an 80% factor only to sustained loads of 3 hours or
    /// longer; instantaneous whole-panel peaks are referenced to the full
    /// rating. Consumers sizing sustained loads apply the 80% continuous
    /// planning margin explicitly at their own seam: this helper never
    /// bakes a hidden derate into instantaneous capacity.
    ///
    /// Returns `None` when the service declares no `main_breaker_a`, or
    /// when `voltage_pu` is negative or non-finite. Zero per-unit voltage
    /// (a dead bus) is `Some(0.0)`, not `None`, including its `-0.0`
    /// spelling.
    #[must_use]
    pub fn nominal_capacity_va(&self, voltage_pu: f64) -> Option<f64> {
        let main_breaker_a = f64::from(self.main_breaker_a?);
        if !voltage_pu.is_finite() || voltage_pu < 0.0 {
            return None;
        }
        if voltage_pu == 0.0 {
            return Some(0.0);
        }
        Some(main_breaker_a * self.power_voltage_factor_v() * voltage_pu)
    }

    /// Every check on the declared service: the line-to-neutral voltage is
    /// finite in `[50.0, 1000.0] V`, the line-to-line voltage is present
    /// exactly when the phase requires it and within the phase's tolerance
    /// of the line-to-neutral value, the declared ampacities are positive,
    /// and the busbar rating is at least the main breaker rating.
    ///
    /// # Errors
    ///
    /// [`HaresError::InvalidState`] naming the field, the value and the
    /// violated rule.
    pub fn validate(&self) -> Result<(), HaresError> {
        if !(self.line_to_neutral_v.is_finite()
            && (MIN_SERVICE_VOLTAGE_V..=MAX_SERVICE_VOLTAGE_V).contains(&self.line_to_neutral_v))
        {
            return Err(HaresError::InvalidState(format!(
                "electrical service line_to_neutral_v must be finite and in \
                 [{MIN_SERVICE_VOLTAGE_V}, {MAX_SERVICE_VOLTAGE_V}] V, got {}",
                self.line_to_neutral_v
            )));
        }
        match self.phase {
            ServicePhase::SinglePhase => {
                if self.line_to_line_v.is_some() {
                    return Err(HaresError::InvalidState(
                        "electrical service line_to_line_v must be absent for a single-phase \
                         service: a two-wire service has no line-to-line voltage"
                            .to_string(),
                    ));
                }
            }
            ServicePhase::SplitPhase => {
                let expected = 2.0 * self.line_to_neutral_v;
                let Some(v_ll) = self.line_to_line_v else {
                    return Err(HaresError::InvalidState(
                        "electrical service line_to_line_v is required for a split-phase \
                         service: it is twice line_to_neutral_v"
                            .to_string(),
                    ));
                };
                if !v_ll.is_finite() || !(expected * 0.99..=expected * 1.01).contains(&v_ll) {
                    return Err(HaresError::InvalidState(format!(
                        "electrical service line_to_line_v must be within 1% of twice \
                         line_to_neutral_v ({expected} V) for a split-phase service, got {v_ll}"
                    )));
                }
            }
            ServicePhase::ThreePhaseWye => {
                let expected = 3.0_f64.sqrt() * self.line_to_neutral_v;
                let Some(v_ll) = self.line_to_line_v else {
                    return Err(HaresError::InvalidState(
                        "electrical service line_to_line_v is required for a three-phase wye \
                         service: it is sqrt(3) times line_to_neutral_v"
                            .to_string(),
                    ));
                };
                if !v_ll.is_finite() || !(expected * 0.98..=expected * 1.02).contains(&v_ll) {
                    return Err(HaresError::InvalidState(format!(
                        "electrical service line_to_line_v must be within 2% of sqrt(3) times \
                         line_to_neutral_v ({expected} V) for a three-phase wye service, got {v_ll}"
                    )));
                }
            }
        }
        if self.main_breaker_a == Some(0) {
            return Err(HaresError::InvalidState(
                "electrical service main_breaker_a must be positive".to_string(),
            ));
        }
        if self.busbar_rating_a == Some(0) {
            return Err(HaresError::InvalidState(
                "electrical service busbar_rating_a must be positive".to_string(),
            ));
        }
        if let (Some(busbar), Some(main)) = (self.busbar_rating_a, self.main_breaker_a)
            && busbar < main
        {
            return Err(HaresError::InvalidState(format!(
                "electrical service busbar_rating_a ({busbar} A) must be at least \
                 main_breaker_a ({main} A)"
            )));
        }
        Ok(())
    }
}

/// The explicit-table field shape: the serde form a non-preset service
/// deserialises from, with `deny_unknown_fields` so a misspelled key fails
/// closed instead of silently taking a default.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceFields {
    #[serde(default)]
    phase: ServicePhase,
    line_to_neutral_v: f64,
    #[serde(default)]
    line_to_line_v: Option<f64>,
    standard: ElectricalStandard,
    #[serde(default)]
    busbar_rule: BusbarRule,
    #[serde(default)]
    main_breaker_a: Option<u32>,
    #[serde(default)]
    busbar_rating_a: Option<u32>,
}

impl From<ServiceFields> for ElectricalService {
    fn from(fields: ServiceFields) -> Self {
        Self {
            phase: fields.phase,
            line_to_neutral_v: fields.line_to_neutral_v,
            line_to_line_v: fields.line_to_line_v,
            standard: fields.standard,
            busbar_rule: fields.busbar_rule,
            main_breaker_a: fields.main_breaker_a,
            busbar_rating_a: fields.busbar_rating_a,
        }
    }
}

impl Serialize for ElectricalService {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let Some(name) = self.preset_name() {
            return serializer.serialize_str(name);
        }
        // The four always-present fields plus the options that are set, so
        // the map length hint is exact for non-self-describing formats.
        let optionals = usize::from(self.line_to_line_v.is_some())
            + usize::from(self.main_breaker_a.is_some())
            + usize::from(self.busbar_rating_a.is_some());
        let mut map = serializer.serialize_map(Some(4 + optionals))?;
        map.serialize_entry("phase", &self.phase)?;
        map.serialize_entry("line_to_neutral_v", &self.line_to_neutral_v)?;
        if let Some(v_ll) = self.line_to_line_v {
            map.serialize_entry("line_to_line_v", &v_ll)?;
        }
        map.serialize_entry("standard", &self.standard)?;
        map.serialize_entry("busbar_rule", &self.busbar_rule)?;
        if let Some(main) = self.main_breaker_a {
            map.serialize_entry("main_breaker_a", &main)?;
        }
        if let Some(busbar) = self.busbar_rating_a {
            map.serialize_entry("busbar_rating_a", &busbar)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ElectricalService {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ServiceVisitor;

        impl<'de> Visitor<'de> for ServiceVisitor {
            type Value = ElectricalService;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an electrical service preset name or table")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                ElectricalService::from_preset(value).ok_or_else(|| {
                    let names: Vec<&str> = PRESETS.iter().map(|(name, _)| *name).collect();
                    E::custom(format!(
                        "unknown electrical service preset '{value}'; expected one of: {}",
                        names.join(", ")
                    ))
                })
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let fields =
                    ServiceFields::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(ElectricalService::from(fields))
            }
        }

        deserializer.deserialize_any(ServiceVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_carry_their_declared_topology_and_voltages() {
        let split = ElectricalService::north_america_split_phase();
        assert_eq!(split.phase, ServicePhase::SplitPhase);
        assert_eq!(split.line_to_neutral_v, 120.0);
        assert_eq!(split.line_to_line_v, Some(240.0));
        assert_eq!(split.standard, ElectricalStandard::Nec);
        assert_eq!(split.busbar_rule, BusbarRule::Nec120PercentOppositeEnds);
        assert_eq!(split.main_breaker_a, None);
        assert_eq!(split.busbar_rating_a, None);

        let na_three_phase = ElectricalService::north_america_three_phase_208v();
        assert_eq!(na_three_phase.phase, ServicePhase::ThreePhaseWye);
        assert_eq!(na_three_phase.line_to_neutral_v, 120.0);
        assert_eq!(na_three_phase.line_to_line_v, Some(208.0));
        assert_eq!(na_three_phase.standard, ElectricalStandard::Nec);
        assert_eq!(
            na_three_phase.busbar_rule,
            BusbarRule::Nec120PercentOppositeEnds
        );

        let iec_single = ElectricalService::iec_single_phase_230v();
        assert_eq!(iec_single.phase, ServicePhase::SinglePhase);
        assert_eq!(iec_single.line_to_neutral_v, 230.0);
        assert_eq!(iec_single.line_to_line_v, None);
        assert_eq!(iec_single.standard, ElectricalStandard::Iec);
        assert_eq!(iec_single.busbar_rule, BusbarRule::ServiceRated);

        let iec_three_phase = ElectricalService::iec_three_phase_400v();
        assert_eq!(iec_three_phase.phase, ServicePhase::ThreePhaseWye);
        assert_eq!(iec_three_phase.line_to_neutral_v, 230.0);
        assert_eq!(iec_three_phase.line_to_line_v, Some(400.0));
        assert_eq!(iec_three_phase.standard, ElectricalStandard::Iec);
        assert_eq!(iec_three_phase.busbar_rule, BusbarRule::ServiceRated);
    }

    #[test]
    fn preset_names_round_trip_through_the_constructor() {
        for name in [
            "north_america_split_phase",
            "north_america_three_phase_208v",
            "iec_single_phase_230v",
            "iec_three_phase_400v",
        ] {
            let service = ElectricalService::from_preset(name)
                .unwrap_or_else(|| panic!("'{name}' is a published preset"));
            assert_eq!(service.preset_name(), Some(name));
        }
        assert_eq!(ElectricalService::from_preset("not_a_preset"), None);
    }

    #[test]
    fn every_preset_validates() {
        for name in [
            "north_america_split_phase",
            "north_america_three_phase_208v",
            "iec_single_phase_230v",
            "iec_three_phase_400v",
        ] {
            let service = ElectricalService::from_preset(name).expect("published preset");
            assert!(service.validate().is_ok(), "'{name}' must validate");
        }
    }

    #[test]
    fn deserializes_a_preset_string() {
        let service: ElectricalService =
            serde_json::from_str("\"iec_three_phase_400v\"").expect("a preset string");
        assert_eq!(service, ElectricalService::iec_three_phase_400v());
    }

    #[test]
    fn deserializes_an_explicit_table_with_defaulted_rule_and_phase() {
        let service: ElectricalService = serde_json::from_str(
            r#"{"line_to_neutral_v": 230.0, "line_to_line_v": 400.0, "standard": "iec"}"#,
        )
        .expect("an explicit table");
        assert_eq!(
            service,
            ElectricalService {
                phase: ServicePhase::SplitPhase,
                line_to_neutral_v: 230.0,
                line_to_line_v: Some(400.0),
                standard: ElectricalStandard::Iec,
                busbar_rule: BusbarRule::ServiceRated,
                main_breaker_a: None,
                busbar_rating_a: None,
            }
        );
    }

    #[test]
    fn explicit_table_keeps_its_declared_phase_and_rule() {
        let service: ElectricalService = serde_json::from_str(
            r#"{"phase": "three_phase_wye", "line_to_neutral_v": 230.0, "line_to_line_v": 400.0,
                "standard": "iec", "busbar_rule": "iec_load_side_summation",
                "main_breaker_a": 80, "busbar_rating_a": 100}"#,
        )
        .expect("an explicit table");
        assert_eq!(service.phase, ServicePhase::ThreePhaseWye);
        assert_eq!(service.busbar_rule, BusbarRule::IecLoadSideSummation);
        assert_eq!(service.main_breaker_a, Some(80));
        assert_eq!(service.busbar_rating_a, Some(100));
    }

    #[test]
    fn explicit_table_requires_standard_and_line_to_neutral_voltage() {
        let missing_standard =
            serde_json::from_str::<ElectricalService>(r#"{"line_to_neutral_v": 230.0}"#);
        assert!(
            missing_standard.is_err(),
            "standard is required on an explicit table"
        );
        let missing_voltage = serde_json::from_str::<ElectricalService>(r#"{"standard": "iec"}"#);
        assert!(
            missing_voltage.is_err(),
            "line_to_neutral_v is required on an explicit table"
        );
    }

    #[test]
    fn explicit_table_rejects_an_unknown_key() {
        let err = serde_json::from_str::<ElectricalService>(
            r#"{"line_to_neutral_v": 230.0, "standard": "iec", "phase_count": 3}"#,
        )
        .expect_err("an unknown key fails closed");
        assert!(
            err.to_string().contains("phase_count"),
            "the error names the unknown key, got: {err}"
        );
    }

    #[test]
    fn an_unknown_preset_string_names_the_published_presets() {
        let err = serde_json::from_str::<ElectricalService>("\"european_230v\"")
            .expect_err("an unknown preset fails closed");
        let message = err.to_string();
        assert!(
            message.contains("european_230v"),
            "the error names the rejected value, got: {message}"
        );
        assert!(
            message.contains("north_america_split_phase"),
            "the error lists the published presets, got: {message}"
        );
    }

    #[test]
    fn preset_serializes_back_to_its_name() {
        let json = serde_json::to_string(&ElectricalService::north_america_split_phase())
            .expect("a preset serializes");
        assert_eq!(json, "\"north_america_split_phase\"");
    }

    #[test]
    fn non_preset_service_round_trips_through_the_explicit_table() {
        let service = ElectricalService {
            phase: ServicePhase::ThreePhaseWye,
            line_to_neutral_v: 240.0,
            line_to_line_v: Some(415.0),
            standard: ElectricalStandard::Iec,
            busbar_rule: BusbarRule::IecLoadSideSummation,
            main_breaker_a: Some(63),
            busbar_rating_a: Some(100),
        };
        let json = serde_json::to_string(&service).expect("serializes");
        assert!(
            json.contains("line_to_neutral_v"),
            "a non-preset service serializes as a table, got: {json}"
        );
        let decoded: ElectricalService = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(decoded, service);
    }

    #[test]
    fn validate_rejects_line_to_neutral_outside_the_service_range() {
        for invalid in [0.0, 49.9, 1000.1, f64::NAN, f64::INFINITY] {
            let service = ElectricalService {
                line_to_neutral_v: invalid,
                ..ElectricalService::iec_single_phase_230v()
            };
            let err = service.validate().expect_err("out of range must fail");
            assert!(
                err.to_string().contains("line_to_neutral_v"),
                "the error names the field, got: {err}"
            );
        }
    }

    #[test]
    fn validate_rejects_a_single_phase_service_with_a_line_to_line_voltage() {
        let service = ElectricalService {
            line_to_line_v: Some(400.0),
            ..ElectricalService::iec_single_phase_230v()
        };
        let err = service
            .validate()
            .expect_err("single phase has no line-to-line");
        assert!(err.to_string().contains("line_to_line_v"), "got: {err}");
    }

    #[test]
    fn validate_checks_the_split_phase_line_to_line_tolerance() {
        let within = ElectricalService {
            line_to_line_v: Some(240.0 * 1.009),
            ..ElectricalService::north_america_split_phase()
        };
        assert!(within.validate().is_ok(), "within 1% must pass");
        for invalid in [None, Some(230.0), Some(f64::NAN)] {
            let service = ElectricalService {
                line_to_line_v: invalid,
                ..ElectricalService::north_america_split_phase()
            };
            let err = service
                .validate()
                .expect_err("a split-phase line-to-line outside 1% must fail");
            assert!(err.to_string().contains("line_to_line_v"), "got: {err}");
        }
    }

    #[test]
    fn validate_checks_the_three_phase_wye_line_to_line_tolerance() {
        // 230/400 V, 240/415 V and 220/380 V are all accepted.
        for v_ln in [230.0, 240.0, 220.0] {
            let service = ElectricalService {
                phase: ServicePhase::ThreePhaseWye,
                line_to_neutral_v: v_ln,
                line_to_line_v: Some(3.0_f64.sqrt() * v_ln),
                standard: ElectricalStandard::Iec,
                busbar_rule: BusbarRule::ServiceRated,
                main_breaker_a: None,
                busbar_rating_a: None,
            };
            assert!(service.validate().is_ok(), "{v_ln} V wye must pass");
        }
        for invalid in [None, Some(300.0), Some(f64::NAN)] {
            let service = ElectricalService {
                line_to_line_v: invalid,
                ..ElectricalService::iec_three_phase_400v()
            };
            let err = service
                .validate()
                .expect_err("a three-phase line-to-line outside 2% must fail");
            assert!(err.to_string().contains("line_to_line_v"), "got: {err}");
        }
    }

    #[test]
    fn validate_accepts_exact_phase_voltage_tolerance_boundaries() {
        for line_to_line_v in [237.6, 242.4] {
            let service = ElectricalService {
                line_to_line_v: Some(line_to_line_v),
                ..ElectricalService::north_america_split_phase()
            };
            assert!(
                service.validate().is_ok(),
                "120/{line_to_line_v} V is exactly on the split-phase 1% boundary"
            );
        }

        let expected = 3.0_f64.sqrt() * 230.0;
        for line_to_line_v in [expected * 0.98, expected * 1.02] {
            let service = ElectricalService {
                line_to_line_v: Some(line_to_line_v),
                ..ElectricalService::iec_three_phase_400v()
            };
            assert!(
                service.validate().is_ok(),
                "230/{line_to_line_v} V is exactly on the three-phase 2% boundary"
            );
        }
    }

    #[test]
    fn validate_rejects_zero_ampacities_and_a_busbar_below_the_main_breaker() {
        let zero_main = ElectricalService {
            main_breaker_a: Some(0),
            ..ElectricalService::north_america_split_phase()
        };
        assert!(zero_main.validate().is_err());

        let zero_busbar = ElectricalService {
            busbar_rating_a: Some(0),
            ..ElectricalService::north_america_split_phase()
        };
        assert!(zero_busbar.validate().is_err());

        let busbar_below_main = ElectricalService {
            main_breaker_a: Some(200),
            busbar_rating_a: Some(150),
            ..ElectricalService::north_america_split_phase()
        };
        let err = busbar_below_main
            .validate()
            .expect_err("the busbar must be at least the main breaker");
        assert!(err.to_string().contains("busbar_rating_a"), "got: {err}");

        let equal = ElectricalService {
            main_breaker_a: Some(200),
            busbar_rating_a: Some(200),
            ..ElectricalService::north_america_split_phase()
        };
        assert!(equal.validate().is_ok(), "equal ratings are valid");
    }

    #[test]
    fn power_voltage_factor_is_the_phase_appropriate_voltage() {
        assert_eq!(
            ElectricalService::north_america_split_phase().power_voltage_factor_v(),
            240.0
        );
        assert_eq!(
            ElectricalService::iec_single_phase_230v().power_voltage_factor_v(),
            230.0
        );
        assert!(
            (ElectricalService::iec_three_phase_400v().power_voltage_factor_v()
                - 3.0_f64.sqrt() * 400.0)
                .abs()
                < 1e-9,
            "three-phase wye uses sqrt(3) times the line-to-line voltage"
        );
    }

    #[test]
    fn nominal_capacity_is_the_breaker_rating_times_the_phase_voltage_factor() {
        // Split phase 240 V: 100 A * 240 V = 24 kVA.
        let split = ElectricalService {
            main_breaker_a: Some(100),
            ..ElectricalService::north_america_split_phase()
        };
        assert_eq!(split.nominal_capacity_va(1.0), Some(24_000.0));

        // Single phase 230 V: 63 A * 230 V.
        let single = ElectricalService {
            main_breaker_a: Some(63),
            ..ElectricalService::iec_single_phase_230v()
        };
        assert_eq!(single.nominal_capacity_va(1.0), Some(63.0 * 230.0));

        // A 120 V single-phase service (not a preset) uses its
        // line-to-neutral voltage: 100 A * 120 V.
        let single_120 = ElectricalService {
            phase: ServicePhase::SinglePhase,
            line_to_neutral_v: 120.0,
            line_to_line_v: None,
            standard: ElectricalStandard::Nec,
            busbar_rule: BusbarRule::ServiceRated,
            main_breaker_a: Some(100),
            busbar_rating_a: None,
        };
        assert_eq!(single_120.nominal_capacity_va(1.0), Some(12_000.0));

        // Three-phase wye 400 V: 100 A * sqrt(3) * 400 V.
        let wye = ElectricalService {
            main_breaker_a: Some(100),
            ..ElectricalService::iec_three_phase_400v()
        };
        assert_eq!(
            wye.nominal_capacity_va(1.0),
            Some(100.0 * 3.0_f64.sqrt() * 400.0)
        );
    }

    #[test]
    fn nominal_capacity_scales_with_per_unit_voltage() {
        let split = ElectricalService {
            main_breaker_a: Some(200),
            ..ElectricalService::north_america_split_phase()
        };
        assert_eq!(split.nominal_capacity_va(0.9), Some(200.0 * 240.0 * 0.9));
        assert_eq!(split.nominal_capacity_va(1.1), Some(200.0 * 240.0 * 1.1));
    }

    #[test]
    fn nominal_capacity_is_none_without_a_breaker_or_at_a_degenerate_voltage() {
        assert_eq!(
            ElectricalService::north_america_split_phase().nominal_capacity_va(1.0),
            None,
            "a service with no declared main breaker has no capacity"
        );
        let split = ElectricalService {
            main_breaker_a: Some(100),
            ..ElectricalService::north_america_split_phase()
        };
        for voltage_pu in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
            assert_eq!(
                split.nominal_capacity_va(voltage_pu),
                None,
                "non-finite or negative voltage has no capacity"
            );
        }
        // A dead bus, including its -0.0 spelling, zeroes the capacity
        // rather than failing it.
        assert_eq!(split.nominal_capacity_va(0.0), Some(0.0));
        assert_eq!(split.nominal_capacity_va(-0.0), Some(0.0));
    }

    #[test]
    fn ampacity_standards_publish_their_full_series() {
        assert_eq!(
            AmpacityStandard::NecResidential.ratings(),
            &[100, 125, 150, 200, 225, 400]
        );
        assert_eq!(
            AmpacityStandard::Iec60898_1.ratings(),
            &[6, 8, 10, 13, 16, 20, 25, 32, 40, 50, 63, 80, 100, 125]
        );
    }
}
