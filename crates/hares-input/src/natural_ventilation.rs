//! The reserved `natural_ventilation` override: the operable-window control
//! policy's canonical configuration.
//!
//! [`NaturalVentilationOverride`] is the raw JSON/TOML shape a caller writes
//! into a dwelling's override map. [`NaturalVentilationControlConfig`] is the
//! validated, mode-resolved shape the assembly consumes and the replay path
//! round-trips: every field is present, so a serialized config re-resolves to
//! itself bit for bit. The assembly converts it into the envelope's typed
//! [`hares_envelope::NaturalVentilationPolicy`] once, after validation.

use hares_envelope::NaturalVentilationConfig;
use hares_types::{Bounds, DescribeFields, HaresError, ScheduleSourceConfig};
use serde::{Deserialize, Serialize};

/// The reserved override-map key the natural-ventilation config deserialises
/// from. The architectural peer of `hares_input::ENVELOPE_OVERRIDE_KEY`.
pub const NATURAL_VENTILATION_OVERRIDE_KEY: &str = "natural_ventilation";

/// The four operable-window control modes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NaturalVentilationMode {
    /// The OCHRE comfort gate, with optional schedule and cutoffs.
    #[default]
    AutomaticComfort,
    /// A stateless schedule drives the opening fraction, bypassing the
    /// comfort gate so reverse-stack and night-flush schedules work.
    Scheduled,
    /// A constant multiplier of one: open to `open_fraction` whenever the
    /// step is available.
    ForcedOpen,
    /// Natural ventilation is disabled.
    NoVent,
}

impl NaturalVentilationMode {
    /// The mode label the resolved read-back reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AutomaticComfort => "automatic_comfort",
            Self::Scheduled => "scheduled",
            Self::ForcedOpen => "forced_open",
            Self::NoVent => "no_vent",
        }
    }
}

/// The raw `natural_ventilation` override DTO.
///
/// Every field is optional so the mode-dependent defaults apply. An absent
/// key takes the default; for `Option` fields other than the humidity cutoff,
/// JSON `null` also means absent. The double-option
/// `max_outdoor_humidity_ratio` instead distinguishes an
/// absent key (the mode default) from an explicit `null` (the cutoff is
/// cleared), because its `AutomaticComfort` default is non-`None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalVentilationOverride {
    /// The control mode. Defaults to `automatic_comfort`.
    #[serde(default)]
    pub mode: NaturalVentilationMode,
    /// Runtime fraction of each aperture's openable area that is open.
    /// Defaults to `0.20`.
    #[serde(default)]
    pub open_fraction: Option<f64>,
    /// A stateless schedule multiplying the opening fraction. Rejected in
    /// `forced_open` and `no_vent` modes.
    #[serde(default)]
    pub schedule: Option<ScheduleSourceConfig>,
    /// Whether an active indoor space-conditioning unit closes the windows.
    /// Defaults to `true`.
    #[serde(default)]
    pub close_on_hvac: Option<bool>,
    /// Comfort base temperature [°C]. `automatic_comfort` only; defaults to
    /// `22.778`.
    #[serde(default)]
    pub t_base_c: Option<f64>,
    /// Outdoor temperature below which flow is suppressed.
    #[serde(default)]
    pub min_outdoor_temp_c: Option<f64>,
    /// Outdoor temperature above which flow is suppressed.
    #[serde(default)]
    pub max_outdoor_temp_c: Option<f64>,
    /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
    /// suppressed. Absent defaults to `0.0115` in `automatic_comfort` and to
    /// `None` in the other modes; an explicit `null` clears it.
    ///
    /// The `skip_serializing_if` keeps the absent (`None`) and explicit-null
    /// (`Some(None)`) states distinct on the wire, so a serialized override
    /// re-resolves to itself.
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_outdoor_humidity_ratio: Option<Option<f64>>,
    /// Air-change cap [1/h] applied outside the pressure solve. Defaults to
    /// `20.0`.
    #[serde(default)]
    pub max_ach: Option<f64>,
}

/// Deserialise a field that distinguishes absent (`None`), an explicit JSON
/// `null` (`Some(None)`) and a value (`Some(Some(v))`). `#[serde(default)]`
/// supplies the absent case.
fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<f64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<f64>::deserialize(deserializer).map(Some)
}

/// The validated, mode-resolved natural-ventilation configuration.
///
/// This is the canonical carrier stored under
/// [`NATURAL_VENTILATION_OVERRIDE_KEY`]: the assembly reads it, the replay
/// path round-trips it, and `DwellingSettings::with_natural_ventilation`
/// inserts it. Every field is present, so it re-resolves to itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NaturalVentilationControlConfig {
    /// The control mode.
    pub mode: NaturalVentilationMode,
    /// Runtime fraction of each aperture's openable area that is open.
    pub open_fraction: f64,
    /// The stateless schedule, when the mode declares one.
    pub schedule: Option<ScheduleSourceConfig>,
    /// Whether an active indoor space-conditioning unit closes the windows.
    pub close_on_hvac: bool,
    /// Comfort base temperature [°C], `Some` only in `automatic_comfort`.
    pub t_base_c: Option<f64>,
    /// Outdoor temperature below which flow is suppressed.
    pub min_outdoor_temp_c: Option<f64>,
    /// Outdoor temperature above which flow is suppressed.
    pub max_outdoor_temp_c: Option<f64>,
    /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
    /// suppressed.
    pub max_outdoor_humidity_ratio: Option<f64>,
    /// Air-change cap [1/h] applied outside the pressure solve.
    pub max_ach: f64,
}

impl NaturalVentilationOverride {
    /// Resolve the override into the validated configuration, applying the
    /// mode-dependent defaults and failing closed on every boundary
    /// invariant.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] naming the offending field when a value is
    /// out of range, a mode reads a field it does not support, a `scheduled`
    /// mode omits its schedule, a schedule is stateful/stochastic or outside
    /// `[0, 1]`, or a constant schedule is supplied (express a constant
    /// opening fraction with `forced_open`).
    pub fn resolve(self) -> Result<NaturalVentilationControlConfig, HaresError> {
        let NaturalVentilationOverride {
            mode,
            open_fraction,
            schedule,
            close_on_hvac,
            t_base_c,
            min_outdoor_temp_c,
            max_outdoor_temp_c,
            max_outdoor_humidity_ratio,
            max_ach,
        } = self;

        let open_fraction =
            open_fraction.unwrap_or(NaturalVentilationConfig::DEFAULT_OPEN_FRACTION);
        if !open_fraction.is_finite() || !(0.0..=1.0).contains(&open_fraction) {
            return Err(field_error(
                "open_fraction",
                format!("must be finite and in [0, 1], got {open_fraction}"),
            ));
        }
        let close_on_hvac = close_on_hvac.unwrap_or(true);
        let max_ach = max_ach.unwrap_or(NaturalVentilationConfig::DEFAULT_MAX_ACH);
        if !max_ach.is_finite() || max_ach <= 0.0 {
            return Err(field_error(
                "max_ach",
                format!("must be finite and positive, got {max_ach}"),
            ));
        }
        // `None` outer = absent, `Some(None)` = explicit null, `Some(Some(v))`
        // = a value.
        let humidity_supplied = max_outdoor_humidity_ratio.is_some();
        let humidity = max_outdoor_humidity_ratio.flatten();
        if let Some(value) = humidity
            && (!value.is_finite() || value <= 0.0)
        {
            return Err(field_error(
                "max_outdoor_humidity_ratio",
                format!("must be finite and positive, got {value}"),
            ));
        }
        let min_outdoor_temp_c = validate_optional_temp("min_outdoor_temp_c", min_outdoor_temp_c)?;
        let max_outdoor_temp_c = validate_optional_temp("max_outdoor_temp_c", max_outdoor_temp_c)?;
        if let (Some(min), Some(max)) = (min_outdoor_temp_c, max_outdoor_temp_c)
            && min >= max
        {
            return Err(field_error(
                "max_outdoor_temp_c",
                format!("must exceed min_outdoor_temp_c ({min}), got {max}"),
            ));
        }
        if let Some(source) = &schedule {
            validate_schedule(source)?;
        }

        let (t_base_c, humidity, schedule) = match mode {
            NaturalVentilationMode::AutomaticComfort => {
                let t_base_c = match t_base_c {
                    Some(value) if !value.is_finite() => {
                        return Err(field_error(
                            "t_base_c",
                            format!("must be finite, got {value}"),
                        ));
                    }
                    Some(value) => value,
                    None => NaturalVentilationConfig::DEFAULT_T_BASE_C,
                };
                let humidity = if humidity_supplied {
                    humidity
                } else {
                    Some(NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO)
                };
                (Some(t_base_c), humidity, schedule)
            }
            NaturalVentilationMode::Scheduled => {
                if t_base_c.is_some() {
                    return Err(field_error(
                        "t_base_c",
                        "is not supported in scheduled mode; the comfort gate is bypassed",
                    ));
                }
                let Some(schedule) = schedule else {
                    return Err(field_error(
                        "schedule",
                        "is required in scheduled mode and has no default",
                    ));
                };
                (None, humidity, Some(schedule))
            }
            NaturalVentilationMode::ForcedOpen => {
                if t_base_c.is_some() {
                    return Err(field_error(
                        "t_base_c",
                        "is not supported in forced_open mode; the comfort gate is bypassed",
                    ));
                }
                if schedule.is_some() {
                    return Err(field_error(
                        "schedule",
                        "is not supported in forced_open mode; use the open_fraction",
                    ));
                }
                (None, humidity, None)
            }
            NaturalVentilationMode::NoVent => {
                if t_base_c.is_some() {
                    return Err(field_error("t_base_c", "is not supported in no_vent mode"));
                }
                if schedule.is_some() {
                    return Err(field_error("schedule", "is not supported in no_vent mode"));
                }
                if humidity.is_some() {
                    return Err(field_error(
                        "max_outdoor_humidity_ratio",
                        "is not supported in no_vent mode",
                    ));
                }
                if min_outdoor_temp_c.is_some() {
                    return Err(field_error(
                        "min_outdoor_temp_c",
                        "is not supported in no_vent mode",
                    ));
                }
                if max_outdoor_temp_c.is_some() {
                    return Err(field_error(
                        "max_outdoor_temp_c",
                        "is not supported in no_vent mode",
                    ));
                }
                (None, None, None)
            }
        };

        Ok(NaturalVentilationControlConfig {
            mode,
            open_fraction,
            schedule,
            close_on_hvac,
            t_base_c,
            min_outdoor_temp_c,
            max_outdoor_temp_c,
            max_outdoor_humidity_ratio: humidity,
            max_ach,
        })
    }
}

/// Validate a schedule used by an operable-window policy: it must be
/// stateless and its knowable values must lie in `[0, 1]`.
fn validate_schedule(source: &ScheduleSourceConfig) -> Result<(), HaresError> {
    match source {
        ScheduleSourceConfig::Constant(_) => Err(field_error(
            "schedule",
            "a constant schedule cannot be persisted through the tagged schedule \
             representation; express a constant opening fraction with forced_open",
        )),
        ScheduleSourceConfig::DailyProfile {
            weekday,
            weekend,
            month_multipliers,
            max_value,
        } => validate_fraction_products(
            "schedule",
            weekday.iter().chain(weekend.iter()),
            month_multipliers,
            *max_value,
        ),
        ScheduleSourceConfig::SolarAware {
            daytime_fraction,
            evening_fraction,
            overnight_fraction,
            month_multipliers,
            max_value,
            ..
        } => validate_fraction_products(
            "schedule",
            [daytime_fraction, evening_fraction, overnight_fraction].into_iter(),
            month_multipliers,
            *max_value,
        ),
        // A dynamic column is validated on every step by the runtime read.
        ScheduleSourceConfig::ColumnRef { .. } => Ok(()),
        ScheduleSourceConfig::TimeWindows {
            windows, default, ..
        } => {
            if windows.iter().any(|window| window.noise.is_some()) {
                return Err(field_error(
                    "schedule",
                    "a noisy time-window schedule is stochastic and cannot drive \
                     operable windows; use a deterministic schedule",
                ));
            }
            for window in windows {
                if window.start_minute >= 1440 {
                    return Err(field_error(
                        "schedule",
                        format!(
                            "a time-window start_minute {} is outside [0, 1440)",
                            window.start_minute
                        ),
                    ));
                }
                if window.end_minute > 1440 {
                    return Err(field_error(
                        "schedule",
                        format!(
                            "a time-window end_minute {} is outside [0, 1440]",
                            window.end_minute
                        ),
                    ));
                }
                if window.start_minute == window.end_minute {
                    return Err(field_error(
                        "schedule",
                        format!(
                            "a time-window is zero-width (start_minute == end_minute == {}); \
                             use the default instead",
                            window.start_minute
                        ),
                    ));
                }
                if !window.value.is_finite() || !(0.0..=1.0).contains(&window.value) {
                    return Err(field_error(
                        "schedule",
                        format!("a time-window value {} is outside [0, 1]", window.value),
                    ));
                }
            }
            if let Some(default) = default
                && (!default.is_finite() || !(0.0..=1.0).contains(default))
            {
                return Err(field_error(
                    "schedule",
                    format!("the time-window default {default} is outside [0, 1]"),
                ));
            }
            Ok(())
        }
    }
}

/// Validate every product `fraction * multiplier * max_value` lies finitely
/// in `[0, 1]`.
fn validate_fraction_products<'a>(
    field: &str,
    fractions: impl Iterator<Item = &'a f64>,
    month_multipliers: &[f64; 12],
    max_value: f64,
) -> Result<(), HaresError> {
    for fraction in fractions {
        for multiplier in month_multipliers {
            let value = fraction * multiplier * max_value;
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(field_error(
                    field,
                    format!(
                        "the product {fraction} * {multiplier} * {max_value} = {value} \
                         is outside [0, 1]"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn validate_optional_temp(field: &str, value: Option<f64>) -> Result<Option<f64>, HaresError> {
    match value {
        Some(value) if !value.is_finite() => {
            Err(field_error(field, format!("must be finite, got {value}")))
        }
        other => Ok(other),
    }
}

fn field_error(field: &str, reason: impl std::fmt::Display) -> HaresError {
    HaresError::Dwelling(format!(
        "the '{NATURAL_VENTILATION_OVERRIDE_KEY}' override's {field} {reason}"
    ))
}

/// The `natural_ventilation` override as the input schema publishes it: the
/// resolved config's fields with their defaults and bounds, declared here
/// beside the definition so the schema cannot drift from the type. The
/// fields are typed explicitly rather than derived from a sample because an
/// `Option` field's `null` default would otherwise read as a string.
impl DescribeFields for NaturalVentilationControlConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldSchema, ValueType};
        let fraction_bounds = Bounds {
            min: Some(0.0),
            min_exclusive: false,
            max: Some(1.0),
            max_exclusive: false,
        };
        let positive_bounds = Bounds {
            min: Some(0.0),
            min_exclusive: true,
            max: None,
            max_exclusive: false,
        };
        let temp_field = |name: &str, default: serde_json::Value, description: &str| FieldSchema {
            name: name.to_string(),
            value_type: ValueType::Number,
            unit: Some("°C".to_string()),
            default,
            bounds: None,
            description: Some(description.to_string()),
        };
        vec![
            FieldSchema {
                name: "mode".to_string(),
                value_type: ValueType::String,
                unit: None,
                default: serde_json::json!(NaturalVentilationMode::AutomaticComfort.label()),
                bounds: None,
                description: Some(
                    "the operable-window control mode: automatic_comfort, scheduled, \
                     forced_open, or no_vent"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "open_fraction".to_string(),
                value_type: ValueType::Number,
                unit: None,
                default: serde_json::json!(NaturalVentilationConfig::DEFAULT_OPEN_FRACTION),
                bounds: Some(fraction_bounds),
                description: Some(
                    "runtime fraction of each aperture's openable area that is open".to_string(),
                ),
            },
            FieldSchema {
                name: "schedule".to_string(),
                value_type: ValueType::Object,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the stateless schedule multiplying the opening fraction; required in \
                     scheduled mode and rejected in forced_open and no_vent"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "close_on_hvac".to_string(),
                value_type: ValueType::Boolean,
                unit: None,
                default: serde_json::json!(true),
                bounds: None,
                description: Some(
                    "whether an active indoor space-conditioning unit closes the operable \
                     windows"
                        .to_string(),
                ),
            },
            temp_field(
                "t_base_c",
                serde_json::json!(NaturalVentilationConfig::DEFAULT_T_BASE_C),
                "comfort base temperature; automatic_comfort only",
            ),
            temp_field(
                "min_outdoor_temp_c",
                serde_json::Value::Null,
                "outdoor temperature below which flow is suppressed",
            ),
            temp_field(
                "max_outdoor_temp_c",
                serde_json::Value::Null,
                "outdoor temperature above which flow is suppressed",
            ),
            FieldSchema {
                name: "max_outdoor_humidity_ratio".to_string(),
                value_type: ValueType::Number,
                unit: Some("kg/kg".to_string()),
                default: serde_json::json!(
                    NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO
                ),
                bounds: Some(positive_bounds),
                description: Some(
                    "maximum outdoor specific humidity at or above which flow is suppressed"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "max_ach".to_string(),
                value_type: ValueType::Number,
                unit: Some("1/h".to_string()),
                default: serde_json::json!(NaturalVentilationConfig::DEFAULT_MAX_ACH),
                bounds: Some(positive_bounds),
                description: Some("air-change cap applied outside the pressure solve".to_string()),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daily_profile(fraction: f64) -> ScheduleSourceConfig {
        ScheduleSourceConfig::DailyProfile {
            weekday: [fraction; 24],
            weekend: [fraction; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        }
    }

    fn resolve_json(
        value: serde_json::Value,
    ) -> Result<NaturalVentilationControlConfig, HaresError> {
        serde_json::from_value::<NaturalVentilationOverride>(value)
            .expect("the override deserialises")
            .resolve()
    }

    #[test]
    fn default_override_is_automatic_comfort_with_defaults() {
        let config = resolve_json(serde_json::json!({})).expect("the default resolves");
        assert_eq!(config.mode, NaturalVentilationMode::AutomaticComfort);
        assert_eq!(
            config.open_fraction,
            NaturalVentilationConfig::DEFAULT_OPEN_FRACTION
        );
        assert!(config.close_on_hvac);
        assert_eq!(
            config.t_base_c,
            Some(NaturalVentilationConfig::DEFAULT_T_BASE_C)
        );
        assert_eq!(
            config.max_outdoor_humidity_ratio,
            Some(NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO)
        );
        assert_eq!(config.max_ach, NaturalVentilationConfig::DEFAULT_MAX_ACH);
        assert!(config.schedule.is_none());
    }

    #[test]
    fn absent_humidity_takes_the_default_and_null_clears_it() {
        let absent = resolve_json(serde_json::json!({"mode": "automatic_comfort"}))
            .expect("absent humidity resolves");
        assert_eq!(
            absent.max_outdoor_humidity_ratio,
            Some(NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO)
        );
        let cleared = resolve_json(serde_json::json!({
            "mode": "automatic_comfort",
            "max_outdoor_humidity_ratio": null,
        }))
        .expect("explicit null resolves");
        assert_eq!(cleared.max_outdoor_humidity_ratio, None);
    }

    #[test]
    fn scheduled_mode_requires_a_stateless_schedule() {
        let err = resolve_json(serde_json::json!({"mode": "scheduled"}))
            .expect_err("scheduled without a schedule is rejected");
        assert!(err.to_string().contains("schedule"), "{err}");

        let config = resolve_json(serde_json::json!({
            "mode": "scheduled",
            "schedule": daily_profile(0.5),
        }))
        .expect("a scheduled profile resolves");
        assert_eq!(config.mode, NaturalVentilationMode::Scheduled);
        assert_eq!(config.t_base_c, None);
        // Scheduled mode defaults every cutoff off: no silent humidity gate.
        assert_eq!(config.max_outdoor_humidity_ratio, None);
    }

    #[test]
    fn scheduled_mode_rejects_t_base_c() {
        let err = resolve_json(serde_json::json!({
            "mode": "scheduled",
            "schedule": daily_profile(0.5),
            "t_base_c": 20.0,
        }))
        .expect_err("t_base_c is not supported in scheduled mode");
        assert!(err.to_string().contains("t_base_c"), "{err}");
    }

    #[test]
    fn constant_schedule_is_rejected_with_forced_open_guidance() {
        // A `ScheduleSourceConfig::Constant` cannot round-trip through the
        // internally tagged representation, so it is rejected at resolution
        // and the error directs the caller to `forced_open`.
        let err = NaturalVentilationOverride {
            mode: NaturalVentilationMode::Scheduled,
            schedule: Some(ScheduleSourceConfig::Constant(0.5)),
            ..Default::default()
        }
        .resolve()
        .expect_err("a constant schedule is rejected");
        assert!(err.to_string().contains("forced_open"), "{err}");

        // The internally tagged representation cannot even parse a constant.
        let parsed = serde_json::from_value::<NaturalVentilationOverride>(serde_json::json!({
            "mode": "scheduled",
            "schedule": {"kind": "constant", "value": 0.5},
        }));
        assert!(
            parsed.is_err(),
            "the tagged representation rejects a constant"
        );
    }

    #[test]
    fn noisy_time_windows_schedule_is_rejected() {
        use hares_types::{DayFilter, DistributionKind, TimeWindow};
        let noisy = ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow {
                day: DayFilter::Any,
                start_minute: 0,
                end_minute: 1440,
                value: 0.5,
                noise: Some(DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 0.01,
                }),
                min_value: None,
                max_value: None,
            }],
            default: Some(0.5),
            seed: Some([1; 32]),
        };
        let err = NaturalVentilationOverride {
            mode: NaturalVentilationMode::Scheduled,
            schedule: Some(noisy),
            ..Default::default()
        }
        .resolve()
        .expect_err("a noisy schedule is stochastic");
        assert!(err.to_string().contains("stochastic"), "{err}");
    }

    #[test]
    fn out_of_band_time_window_default_is_rejected_at_resolution() {
        let source = ScheduleSourceConfig::TimeWindows {
            windows: Vec::new(),
            default: Some(1.5),
            seed: None,
        };
        let err = NaturalVentilationOverride {
            mode: NaturalVentilationMode::Scheduled,
            schedule: Some(source),
            ..Default::default()
        }
        .resolve()
        .expect_err("a knowable out-of-band default is rejected before runtime");
        assert!(err.to_string().contains("default"), "{err}");
        assert!(err.to_string().contains("outside [0, 1]"), "{err}");
    }

    #[test]
    fn out_of_band_schedule_product_is_rejected() {
        let too_high = ScheduleSourceConfig::DailyProfile {
            weekday: [1.0; 24],
            weekend: [1.0; 24],
            month_multipliers: [2.0; 12],
            max_value: 1.0,
        };
        let err = NaturalVentilationOverride {
            mode: NaturalVentilationMode::Scheduled,
            schedule: Some(too_high),
            ..Default::default()
        }
        .resolve()
        .expect_err("a product above 1 is rejected");
        assert!(err.to_string().contains("outside [0, 1]"), "{err}");
    }

    #[test]
    fn no_vent_rejects_policy_fields_but_accepts_explicit_nulls() {
        let err = resolve_json(serde_json::json!({
            "mode": "no_vent",
            "t_base_c": 20.0,
        }))
        .expect_err("no_vent rejects t_base_c");
        assert!(err.to_string().contains("t_base_c"), "{err}");

        // Explicit nulls are the serialized shape of a NoVent config and must
        // re-resolve, so they are not treated as supplied values.
        let config = resolve_json(serde_json::json!({
            "mode": "no_vent",
            "max_outdoor_humidity_ratio": null,
            "min_outdoor_temp_c": null,
            "max_outdoor_temp_c": null,
        }))
        .expect("explicit nulls re-resolve");
        assert_eq!(config.mode, NaturalVentilationMode::NoVent);
        assert_eq!(config.max_outdoor_humidity_ratio, None);
    }

    #[test]
    fn forced_open_accepts_cutoffs_and_rejects_schedule() {
        let config = resolve_json(serde_json::json!({
            "mode": "forced_open",
            "min_outdoor_temp_c": 10.0,
            "max_outdoor_temp_c": 30.0,
        }))
        .expect("forced_open accepts cutoffs");
        assert_eq!(config.min_outdoor_temp_c, Some(10.0));
        assert_eq!(config.max_outdoor_temp_c, Some(30.0));

        let err = resolve_json(serde_json::json!({
            "mode": "forced_open",
            "schedule": daily_profile(0.5),
        }))
        .expect_err("forced_open rejects a schedule");
        assert!(err.to_string().contains("schedule"), "{err}");
    }

    #[test]
    fn boundary_invariants_fail_closed() {
        for (value, field) in [
            (serde_json::json!({"open_fraction": 1.5}), "open_fraction"),
            (serde_json::json!({"open_fraction": -0.1}), "open_fraction"),
            (serde_json::json!({"max_ach": 0.0}), "max_ach"),
            (
                serde_json::json!({"min_outdoor_temp_c": 30.0, "max_outdoor_temp_c": 20.0}),
                "max_outdoor_temp_c",
            ),
            (
                serde_json::json!({"min_outdoor_temp_c": 20.0, "max_outdoor_temp_c": 20.0}),
                "max_outdoor_temp_c",
            ),
            (
                serde_json::json!({"max_outdoor_humidity_ratio": 0.0}),
                "max_outdoor_humidity_ratio",
            ),
        ] {
            let err = resolve_json(value).expect_err("an out-of-bounds field is rejected");
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
    }

    /// The raw DTO round-trips losslessly: an absent humidity cutoff and an
    /// explicit `null` are distinct on the wire and resolve differently.
    #[test]
    fn override_dto_round_trips_losslessly() {
        for raw in [
            NaturalVentilationOverride::default(),
            NaturalVentilationOverride {
                max_outdoor_humidity_ratio: Some(None),
                ..Default::default()
            },
            NaturalVentilationOverride {
                max_outdoor_humidity_ratio: Some(Some(0.008)),
                ..Default::default()
            },
        ] {
            let resolved = raw.clone().resolve().expect("the override resolves");
            let serialized = serde_json::to_value(&raw).expect("the override serializes");
            let reparsed: NaturalVentilationOverride =
                serde_json::from_value(serialized).expect("the serialized override re-parses");
            assert_eq!(
                reparsed.resolve().expect("the reparsed override resolves"),
                resolved,
                "the DTO round-trips losslessly"
            );
        }
    }

    #[test]
    fn resolved_config_round_trips_through_the_override_shape() {
        for value in [
            serde_json::json!({}),
            serde_json::json!({
                "mode": "automatic_comfort",
                "max_outdoor_humidity_ratio": null,
                "schedule": daily_profile(0.5),
                "close_on_hvac": false,
            }),
            serde_json::json!({
                "mode": "scheduled",
                "schedule": daily_profile(0.25),
                "min_outdoor_temp_c": 12.0,
            }),
            serde_json::json!({"mode": "forced_open", "open_fraction": 1.0}),
            serde_json::json!({"mode": "no_vent"}),
        ] {
            let config = resolve_json(value).expect("the config resolves");
            let serialized = serde_json::to_value(&config).expect("the config serializes");
            let re_resolved = serde_json::from_value::<NaturalVentilationOverride>(serialized)
                .expect("the serialized config re-parses")
                .resolve()
                .expect("the serialized config re-resolves");
            assert_eq!(config, re_resolved, "round trip is bitwise for {config:?}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = serde_json::from_value::<NaturalVentilationOverride>(serde_json::json!({
            "not_a_field": 1.0,
        }))
        .expect_err("an unknown field is rejected");
        assert!(err.to_string().contains("not_a_field"), "{err}");
    }

    #[test]
    fn mode_labels_are_stable() {
        for (mode, label) in [
            (
                NaturalVentilationMode::AutomaticComfort,
                "automatic_comfort",
            ),
            (NaturalVentilationMode::Scheduled, "scheduled"),
            (NaturalVentilationMode::ForcedOpen, "forced_open"),
            (NaturalVentilationMode::NoVent, "no_vent"),
        ] {
            assert_eq!(mode.label(), label);
            assert_eq!(
                serde_json::to_value(mode).expect("the mode serializes"),
                serde_json::json!(label),
                "the serde name matches the label"
            );
        }
    }

    #[test]
    fn schema_field_types_are_accurate() {
        use hares_types::ValueType;
        let fields = <NaturalVentilationControlConfig as DescribeFields>::fields();
        let ty = |name: &str| {
            fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the schema publishes '{name}'"))
                .value_type
        };
        assert_eq!(ty("mode"), ValueType::String);
        assert_eq!(ty("schedule"), ValueType::Object);
        assert_eq!(ty("close_on_hvac"), ValueType::Boolean);
        for number in [
            "open_fraction",
            "t_base_c",
            "min_outdoor_temp_c",
            "max_outdoor_temp_c",
            "max_outdoor_humidity_ratio",
            "max_ach",
        ] {
            assert_eq!(ty(number), ValueType::Number, "{number} is numeric");
        }
    }

    #[test]
    fn schema_publishes_every_resolved_field() {
        let fields = <NaturalVentilationControlConfig as DescribeFields>::fields();
        let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "close_on_hvac",
                "max_ach",
                "max_outdoor_humidity_ratio",
                "max_outdoor_temp_c",
                "min_outdoor_temp_c",
                "mode",
                "open_fraction",
                "schedule",
                "t_base_c",
            ]
        );
    }
}
