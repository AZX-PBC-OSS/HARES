//! The reserved `envelope` override: the calibration scales for the
//! envelope's resolved layers, the soil volumetric heat capacity mode, and
//! the optional numeric soil volumetric heat capacity override for exact
//! ground-model parity attribution. The scales multiply the values the
//! envelope LUT row (or the input's own material layers) resolved to, after
//! that selection: the resistance scale never re-selects a row, so the fit
//! surface in R is continuous, and capacitance moves only through the
//! thermal-mass scale.

use hares_physics::kiva_2d::ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K;
use hares_types::HaresError;
use serde::Deserialize;

/// The reserved override-map key the scales deserialise from.
pub const ENVELOPE_OVERRIDE_KEY: &str = "envelope";

/// How the Kiva foundation ground domains take their soil volumetric heat
/// capacity.
///
/// The default keeps the physical HPXML `<Site><Soil>` capacity
/// `rho * cp = k / alpha` from the site's declared conductivity and
/// diffusivity. `EnergyPlusParity` is an explicit, fail-closed attribution
/// preset for EnergyPlus comparisons: it overrides only the volumetric heat
/// capacity to the pinned OpenStudio-HPXML `BaseMaterial.Soil` values written
/// into ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs
/// (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`, not the EnergyPlus IDD object
/// defaults) while retaining the HPXML conductivity. It is not a physical soil
/// property and never governs by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SoilCapacityMode {
    /// Physical HPXML `<Site><Soil>` capacity `rho * cp = k / alpha` from the
    /// site's declared conductivity and diffusivity (the default).
    #[default]
    #[serde(rename = "physical_hpxml")]
    PhysicalHpxml,
    /// The pinned OpenStudio-HPXML `BaseMaterial.Soil` capacity written into
    /// ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs
    /// (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`, not the EnergyPlus IDD
    /// object default) with the HPXML conductivity.
    #[serde(rename = "energyplus_parity")]
    EnergyPlusParity,
}

impl SoilCapacityMode {
    /// The mode label the input schema publishes.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PhysicalHpxml => "physical_hpxml",
            Self::EnergyPlusParity => "energyplus_parity",
        }
    }

    /// Whether this is the default `physical_hpxml` mode, which serialises
    /// as absent so an untouched override map round-trips byte-identically.
    fn is_default(&self) -> bool {
        matches!(self, Self::PhysicalHpxml)
    }
}

/// The scales every opaque boundary's construction layers multiply by:
/// `opaque_r_scale` on every layer's resistance, `thermal_mass_scale` on
/// every such layer's capacitance. The films are unscaled and the row
/// selection reads the declared R unscaled, so no scale ever changes the
/// selected row. Ground-coupled slabs and foundation walls are outside both
/// scales: their coupled ground domains own the soil heat flow.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvelopeScales {
    /// Every opaque LUT or material layer's resistance multiplies by this,
    /// films unscaled; the row selection reads the declared R unscaled, so
    /// the scale never re-selects a row. Ground-coupled slabs and foundation
    /// walls are outside the scale. Default 1.0, bounds (0, 10].
    pub opaque_r_scale: f64,
    /// Every opaque LUT or material layer's capacitance multiplies by
    /// this; the resistance never moves with it. Ground-coupled slabs and
    /// foundation walls are outside the scale. Default 1.0, bounds (0, 10].
    pub thermal_mass_scale: f64,
    /// The soil volumetric heat capacity mode for the Kiva foundation
    /// domains. Defaults to `physical_hpxml` and is omitted on serialization;
    /// `energyplus_parity` cannot be combined with
    /// `soil_volumetric_heat_capacity_j_m3_k`.
    #[serde(
        default,
        skip_serializing_if = "SoilCapacityMode::is_default",
        deserialize_with = "deserialize_soil_capacity_mode"
    )]
    pub soil_capacity_mode: SoilCapacityMode,
    /// Optional soil volumetric heat capacity override [J/(m^3*K)] for the
    /// Kiva foundation domains. `None` derives `rho * cp` from the site's
    /// physical HPXML conductivity and diffusivity (`k / alpha`) and is
    /// omitted on serialization; a supplied value must be finite and positive
    /// and cannot be combined with the `energyplus_parity` soil capacity
    /// mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_soil_capacity_override"
    )]
    pub soil_volumetric_heat_capacity_j_m3_k: Option<f64>,
}

/// A present soil-capacity mode must be one of the two published tokens;
/// unknown tokens and non-string values are rejected naming the field.
fn deserialize_soil_capacity_mode<'de, D>(deserializer: D) -> Result<SoilCapacityMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    SoilCapacityMode::deserialize(deserializer).map_err(|err| {
        serde::de::Error::custom(format!(
            "soil_capacity_mode must be '{}' or '{}': {err}",
            SoilCapacityMode::PhysicalHpxml.label(),
            SoilCapacityMode::EnergyPlusParity.label()
        ))
    })
}

/// A present soil-capacity override must be a finite positive JSON number:
/// `null`, strings, booleans, arrays and objects are rejected rather than
/// silently treated as an absent override.
fn deserialize_soil_capacity_override<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let number = value.as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
        serde::de::Error::custom(
            "soil_volumetric_heat_capacity_j_m3_k must be a finite positive number",
        )
    })?;
    if number <= 0.0 {
        return Err(serde::de::Error::custom(format!(
            "soil_volumetric_heat_capacity_j_m3_k must be finite and positive, got {number}"
        )));
    }
    Ok(Some(number))
}

impl Default for EnvelopeScales {
    fn default() -> Self {
        Self {
            opaque_r_scale: 1.0,
            thermal_mass_scale: 1.0,
            soil_capacity_mode: SoilCapacityMode::PhysicalHpxml,
            soil_volumetric_heat_capacity_j_m3_k: None,
        }
    }
}

impl EnvelopeScales {
    /// The one check every surface runs: both scales must be finite and
    /// within (0, 10], a numeric soil capacity must be finite and positive,
    /// and the parity mode must not have an override-side capacity conflict.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] naming the offending field and its invalid
    /// value or conflicting mode (the first offending field).
    pub fn validate(&self) -> Result<(), HaresError> {
        for (value, name) in [
            (self.opaque_r_scale, "opaque_r_scale"),
            (self.thermal_mass_scale, "thermal_mass_scale"),
        ] {
            if !value.is_finite() || value <= 0.0 || value > 10.0 {
                return Err(HaresError::Dwelling(format!(
                    "the 'envelope' override's {name} must be finite and within \
                     (0, 10], got {value}"
                )));
            }
        }
        if let Some(value) = self.soil_volumetric_heat_capacity_j_m3_k
            && (!value.is_finite() || value <= 0.0)
        {
            return Err(HaresError::Dwelling(format!(
                "the 'envelope' override's soil_volumetric_heat_capacity_j_m3_k must be \
                 finite and positive, got {value}"
            )));
        }
        // The conflict rule lives in the one resolution function; validating
        // with no building capacity checks the override-side combination.
        self.resolve_soil_volumetric_heat_capacity(None)?;
        Ok(())
    }

    /// Resolve the effective soil volumetric heat capacity [J/(m^3*K)] for
    /// the Kiva foundation domains from this override and the building's
    /// programmatic `soil_volumetric_heat_capacity_j_m3_k` field. `None` lets
    /// the domain derive the physical `rho * cp = k / alpha` capacity from
    /// the site's declared conductivity and diffusivity.
    ///
    /// Under the default `physical_hpxml` mode the numeric override keeps
    /// its precedence over the building's own field. Under
    /// `energyplus_parity` an explicit capacity from either source fails
    /// closed rather than silently choosing a precedence, and the pinned
    /// OpenStudio-HPXML `BaseMaterial.Soil` capacity written into
    /// ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs governs while
    /// the HPXML conductivity stays untouched.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] naming both the mode and the capacity field
    /// when `energyplus_parity` is combined with an explicit capacity.
    pub fn resolve_soil_volumetric_heat_capacity(
        &self,
        building_soil_volumetric_heat_capacity_j_m3_k: Option<f64>,
    ) -> Result<Option<f64>, HaresError> {
        match self.soil_capacity_mode {
            SoilCapacityMode::PhysicalHpxml => Ok(self
                .soil_volumetric_heat_capacity_j_m3_k
                .or(building_soil_volumetric_heat_capacity_j_m3_k)),
            SoilCapacityMode::EnergyPlusParity => {
                if let Some(value) = self.soil_volumetric_heat_capacity_j_m3_k {
                    return Err(soil_capacity_conflict_error(&format!(
                        "soil_volumetric_heat_capacity_j_m3_k ({value})"
                    )));
                }
                if let Some(value) = building_soil_volumetric_heat_capacity_j_m3_k {
                    return Err(soil_capacity_conflict_error(&format!(
                        "the building's soil_volumetric_heat_capacity_j_m3_k ({value})"
                    )));
                }
                Ok(Some(ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K))
            }
        }
    }
}

/// The one fail-closed message for combining the parity soil capacity mode
/// with an explicit capacity, naming the mode and the capacity field.
fn soil_capacity_conflict_error(explicit_capacity: &str) -> HaresError {
    HaresError::Dwelling(format!(
        "the 'envelope' override's soil_capacity_mode 'energyplus_parity' cannot be \
         combined with {explicit_capacity}; supply either the parity mode or an explicit \
         soil volumetric heat capacity, not both"
    ))
}

/// The scales as the input schema publishes them: the two fields with
/// their default 1.0 and bounds (0, 10], the soil capacity mode, and the
/// optional numeric soil capacity override, described beside the definition
/// so the schema cannot drift from the type (the input-schema row's owed
/// fold addition).
impl hares_types::DescribeFields for EnvelopeScales {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{Bounds, FieldMeta, ValueType, describe};
        let bounds = Bounds {
            min: Some(0.0),
            min_exclusive: true,
            max: Some(10.0),
            max_exclusive: false,
        };
        // Both absent-by-default fields need a non-default sample value to
        // serialise, so the schema can describe them; their published
        // defaults are patched below to the real absent values.
        let mut fields = describe(
            &EnvelopeScales {
                soil_capacity_mode: SoilCapacityMode::EnergyPlusParity,
                soil_volumetric_heat_capacity_j_m3_k: Some(1.0),
                ..EnvelopeScales::default()
            },
            &[
                (
                    "opaque_r_scale",
                    FieldMeta {
                        bounds: Some(bounds),
                        description: Some(
                            "every opaque construction layer's resistance multiplies by \
                             this, films unscaled; the LUT row is selected on the \
                             declared R unscaled, so the scale never re-selects a row. \
                             Ground-coupled slabs and foundation walls and the \
                             fenestration are outside the scale",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "thermal_mass_scale",
                    FieldMeta {
                        bounds: Some(bounds),
                        description: Some(
                            "every opaque construction layer's capacitance multiplies \
                             by this; the resistance never moves with it. Ground-coupled \
                             slabs and foundation walls and the fenestration are outside \
                             the scale",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "soil_capacity_mode",
                    FieldMeta {
                        description: Some(
                            "soil volumetric heat capacity mode for the Kiva foundation \
                             domains: physical_hpxml (default) derives the physical \
                             capacity k / alpha from the site's HPXML soil conductivity \
                             and diffusivity; energyplus_parity overrides only the \
                             capacity to the pinned OpenStudio-HPXML BaseMaterial.Soil \
                             values written into ResStock/EnergyPlus \
                             Foundation:Kiva:Settings inputs (1842.3 * 418.7 = \
                             771,371.01 J/(m^3*K)), not the EnergyPlus IDD defaults, \
                             while retaining the HPXML conductivity, and cannot be \
                             combined with soil_volumetric_heat_capacity_j_m3_k",
                        ),
                        ..Default::default()
                    },
                ),
                (
                    "soil_volumetric_heat_capacity_j_m3_k",
                    FieldMeta {
                        bounds: Some(Bounds {
                            min: Some(0.0),
                            min_exclusive: true,
                            max: None,
                            max_exclusive: false,
                        }),
                        unit: Some("J/(m^3*K)"),
                        description: Some(
                            "optional soil volumetric heat capacity override for the \
                             Kiva foundation domains; absent derives the physical \
                             k / alpha capacity from the site soil conductivity and \
                             diffusivity",
                        ),
                    },
                ),
            ],
        );
        if let Some(field) = fields
            .iter_mut()
            .find(|field| field.name == "soil_capacity_mode")
        {
            field.default =
                serde_json::Value::String(SoilCapacityMode::PhysicalHpxml.label().to_string());
        }
        // The sample supplies some numeric override so the optional field is
        // present; publish its absent-by-default value explicitly.
        if let Some(field) = fields
            .iter_mut()
            .find(|field| field.name == "soil_volumetric_heat_capacity_j_m3_k")
        {
            field.value_type = ValueType::Number;
            field.default = serde_json::Value::Null;
        }
        fields
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_unit() {
        let scales = EnvelopeScales::default();
        assert_eq!(scales.opaque_r_scale, 1.0);
        assert_eq!(scales.thermal_mass_scale, 1.0);
        assert_eq!(scales.soil_capacity_mode, SoilCapacityMode::PhysicalHpxml);
        assert_eq!(scales.soil_volumetric_heat_capacity_j_m3_k, None);
        scales.validate().expect("the defaults validate");
        assert_eq!(
            scales
                .resolve_soil_volumetric_heat_capacity(None)
                .expect("the physical default resolves"),
            None,
            "the default mode leaves the physical k / alpha capacity to the domain"
        );
    }

    #[test]
    fn soil_capacity_mode_tokens_are_stable_and_invalid_values_fail_closed() {
        for (mode, label) in [
            (SoilCapacityMode::PhysicalHpxml, "physical_hpxml"),
            (SoilCapacityMode::EnergyPlusParity, "energyplus_parity"),
        ] {
            assert_eq!(mode.label(), label);
            assert_eq!(
                serde_json::to_value(mode).expect("the mode serializes"),
                serde_json::json!(label),
                "the serde name matches the label"
            );
            let parsed: SoilCapacityMode =
                serde_json::from_value(serde_json::json!(label)).expect("the token parses");
            assert_eq!(parsed, mode);
        }
        for (label, value) in [
            ("unknown token", serde_json::json!("energy_plus_parity")),
            ("null", serde_json::json!(null)),
            ("number", serde_json::json!(1)),
            ("bool", serde_json::json!(true)),
            ("array", serde_json::json!(["energyplus_parity"])),
            ("object", serde_json::json!({"mode": "energyplus_parity"})),
        ] {
            let err = serde_json::from_value::<EnvelopeScales>(serde_json::json!({
                "soil_capacity_mode": value,
            }))
            .expect_err("an invalid soil capacity mode must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("soil_capacity_mode")
                    && message.contains("physical_hpxml")
                    && message.contains("energyplus_parity"),
                "{label}: the error names the field and the accepted tokens: {message}"
            );
        }
    }

    #[test]
    fn energyplus_parity_resolves_to_the_pinned_capacity_and_rejects_explicit_capacities() {
        let parity = EnvelopeScales {
            soil_capacity_mode: SoilCapacityMode::EnergyPlusParity,
            ..EnvelopeScales::default()
        };
        parity.validate().expect("the parity mode alone validates");
        let resolved = parity
            .resolve_soil_volumetric_heat_capacity(None)
            .expect("the parity mode resolves");
        assert_eq!(
            resolved.map(f64::to_bits),
            Some(771_371.01_f64.to_bits()),
            "energyplus_parity resolves to exactly 1842.3 * 418.7 = 771,371.01"
        );
        assert_eq!(
            resolved.map(f64::to_bits),
            Some(ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K.to_bits())
        );

        // Combined with the numeric override, validation and resolution both
        // fail closed naming the mode and the capacity field.
        let conflict = EnvelopeScales {
            soil_capacity_mode: SoilCapacityMode::EnergyPlusParity,
            soil_volumetric_heat_capacity_j_m3_k: Some(771_371.01),
            ..EnvelopeScales::default()
        };
        for err in [
            conflict
                .validate()
                .expect_err("the conflict fails validation"),
            conflict
                .resolve_soil_volumetric_heat_capacity(None)
                .expect_err("the conflict fails resolution"),
        ] {
            let message = err.to_string();
            assert!(
                message.contains("soil_capacity_mode")
                    && message.contains("soil_volumetric_heat_capacity_j_m3_k")
                    && message.contains("energyplus_parity"),
                "the conflict error names both fields and the mode: {message}"
            );
        }

        // The building's programmatic capacity is the second explicit source
        // and the parity mode rejects it the same way.
        let err = parity
            .resolve_soil_volumetric_heat_capacity(Some(3.0e6))
            .expect_err("parity mode plus a building capacity fails closed");
        let message = err.to_string();
        assert!(
            message.contains("soil_capacity_mode")
                && message.contains("soil_volumetric_heat_capacity_j_m3_k")
                && message.contains("energyplus_parity"),
            "the building conflict error names both fields and the mode: {message}"
        );

        // The physical default keeps the existing precedence: the numeric
        // override wins over the building field, and either alone resolves.
        let numeric = EnvelopeScales {
            soil_volumetric_heat_capacity_j_m3_k: Some(2.0e6),
            ..EnvelopeScales::default()
        };
        assert_eq!(
            numeric
                .resolve_soil_volumetric_heat_capacity(Some(3.0e6))
                .expect("the numeric override resolves"),
            Some(2.0e6)
        );
        assert_eq!(
            EnvelopeScales::default()
                .resolve_soil_volumetric_heat_capacity(Some(3.0e6))
                .expect("the building capacity resolves"),
            Some(3.0e6)
        );
    }

    #[test]
    fn bounds_are_half_open_zero_exclusive() {
        for (value, field) in [
            (0.0, "opaque_r_scale"),
            (-1.0, "opaque_r_scale"),
            (10.5, "opaque_r_scale"),
            (f64::NAN, "opaque_r_scale"),
            (f64::INFINITY, "opaque_r_scale"),
            (0.0, "thermal_mass_scale"),
            (10.5, "thermal_mass_scale"),
        ] {
            let scales = EnvelopeScales {
                opaque_r_scale: if field == "opaque_r_scale" {
                    value
                } else {
                    1.0
                },
                thermal_mass_scale: if field == "thermal_mass_scale" {
                    value
                } else {
                    1.0
                },
                soil_capacity_mode: SoilCapacityMode::PhysicalHpxml,
                soil_volumetric_heat_capacity_j_m3_k: None,
            };
            let err = scales.validate().expect_err("out of bounds");
            assert!(
                err.to_string().contains(field)
                    && err.to_string().contains("(0, 10]")
                    && err.to_string().contains(&format!("{value}")),
                "the error names the field, the value and the bounds: {err}"
            );
        }
        for value in [0.5, 1.0, 10.0] {
            let scales = EnvelopeScales {
                opaque_r_scale: value,
                thermal_mass_scale: value,
                soil_capacity_mode: SoilCapacityMode::PhysicalHpxml,
                soil_volumetric_heat_capacity_j_m3_k: None,
            };
            scales
                .validate()
                .expect("the bounds are inclusive at 10 and exclusive at 0");
        }
    }

    #[test]
    fn deserialises_with_defaults_and_rejects_unknown_fields() {
        let scales: EnvelopeScales = serde_json::from_value(serde_json::json!({}))
            .expect("an empty object takes the defaults");
        assert_eq!(scales, EnvelopeScales::default());
        let scales: EnvelopeScales = serde_json::from_value(serde_json::json!({
            "opaque_r_scale": 1.25,
            "thermal_mass_scale": 0.8,
        }))
        .expect("the two fields deserialise");
        assert_eq!(scales.opaque_r_scale, 1.25);
        assert_eq!(scales.thermal_mass_scale, 0.8);
        let err = serde_json::from_value::<EnvelopeScales>(serde_json::json!({
            "opaque_r_scales": 2.0,
        }))
        .expect_err("an unknown field is rejected");
        assert!(
            err.to_string().contains("opaque_r_scales"),
            "the error names the unknown field: {err}"
        );
    }

    #[test]
    fn default_and_overridden_scales_round_trip_through_serde_json() {
        let default_json =
            serde_json::to_value(EnvelopeScales::default()).expect("default serializes");
        assert!(
            default_json
                .get("soil_volumetric_heat_capacity_j_m3_k")
                .is_none(),
            "absent soil capacity override must be omitted on serialization, got {default_json}"
        );
        assert!(
            default_json.get("soil_capacity_mode").is_none(),
            "the default physical_hpxml mode must be omitted on serialization, got {default_json}"
        );
        let round_tripped: EnvelopeScales = serde_json::from_value(default_json)
            .expect("serialized default EnvelopeScales must deserialize back");
        assert_eq!(round_tripped, EnvelopeScales::default());

        let overridden = EnvelopeScales {
            opaque_r_scale: 1.2,
            thermal_mass_scale: 0.9,
            soil_capacity_mode: SoilCapacityMode::PhysicalHpxml,
            soil_volumetric_heat_capacity_j_m3_k: Some(2.0e6),
        };
        let overridden_json =
            serde_json::to_value(overridden).expect("overridden scales serialize");
        assert!(
            overridden_json.get("soil_capacity_mode").is_none(),
            "an untouched mode stays omitted beside other overrides, got {overridden_json}"
        );
        let round_tripped_overridden: EnvelopeScales = serde_json::from_value(overridden_json)
            .expect("serialized overridden EnvelopeScales must deserialize back");
        assert_eq!(round_tripped_overridden, overridden);

        let parity = EnvelopeScales {
            soil_capacity_mode: SoilCapacityMode::EnergyPlusParity,
            ..EnvelopeScales::default()
        };
        let parity_json = serde_json::to_value(parity).expect("the parity mode serializes");
        assert_eq!(
            parity_json.get("soil_capacity_mode"),
            Some(&serde_json::json!("energyplus_parity")),
            "the non-default mode serializes its stable token"
        );
        let round_tripped_parity: EnvelopeScales =
            serde_json::from_value(parity_json).expect("the parity mode deserializes back");
        assert_eq!(round_tripped_parity, parity);

        let err = serde_json::from_value::<EnvelopeScales>(serde_json::json!({
            "soil_volumetric_heat_capacity_j_m3_k": null,
        }))
        .expect_err("explicit null must still be rejected");
        assert!(
            err.to_string()
                .contains("soil_volumetric_heat_capacity_j_m3_k"),
            "explicit null error must name the field: {err}"
        );
    }
}
