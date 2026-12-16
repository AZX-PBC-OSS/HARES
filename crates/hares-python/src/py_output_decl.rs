//! Shared declaration parsing for the Python output-variable surfaces.
//!
//! `hares.OutputVariable` (an actor's declaration) and
//! `hares.TelemetryField` (an equipment declaration) are the same value
//! under two names: a name, a unit, a kind, an aggregation, a sampling
//! rule, nullability and a description. Both share this validation and wrap
//! the validated [`TelemetryField`] the engine consumes.

use std::borrow::Cow;
use std::sync::Arc;

use hares_types::{
    AcrossHomes, Aggregation, EnumLabels, Sampling, TelemetryField, Unit, VariableKind,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// The over-time aggregation each non-quantity kind takes (the aggregation
/// rule the decision log gives the kind); a quantity declares its own rule.
fn kind_default_aggregation(kind: &str) -> Option<Aggregation> {
    match kind {
        "energy" => Some(Aggregation::Sum),
        "enum" => Some(Aggregation::Mode),
        "state" | "power" | "temperature" | "ratio" => Some(Aggregation::Mean),
        _ => None,
    }
}

/// The aggregations each kind allows: one per non-quantity kind, and the
/// quantity's three rules (`"sum"`, `"mean"`, `"last"`).
fn kind_allowed_aggregations(kind: &str) -> &'static [&'static str] {
    match kind {
        "energy" => &["sum"],
        "enum" => &["mode"],
        "state" | "power" | "temperature" | "ratio" => &["mean"],
        "quantity" => &["sum", "mean", "last"],
        _ => &[],
    }
}

const KIND_CHOICES: &str = "'energy', 'power', 'temperature', 'ratio', 'state', 'enum', 'quantity'";

/// Parses one output-variable/telemetry-field declaration into the typed
/// [`TelemetryField`] the engine consumes, or fails with a `ValueError`
/// naming the `surface` (for example `"output variable"`) and the offending
/// field. Every Python-facing declaration constructor routes through here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn parse(
    surface: &str,
    name: String,
    unit: String,
    kind: String,
    aggregation: Option<String>,
    across_homes: Option<String>,
    sampling: Option<String>,
    nullable: bool,
    labels: Option<Vec<String>>,
    description: Option<String>,
) -> PyResult<TelemetryField> {
    let sampling = sampling.unwrap_or_else(|| "interval_mean".to_string());
    let description = description.unwrap_or_default();
    let parsed_unit = Unit::from_symbol(&unit).ok_or_else(|| {
        let symbols: Vec<&str> = Unit::ALL.iter().map(|u| u.symbol()).collect();
        PyValueError::new_err(format!(
            "{surface} '{name}': unknown unit symbol '{unit}'; the unit must be a \
             Unit symbol, one of: {}",
            symbols.join(", ")
        ))
    })?;
    if !matches!(
        kind.as_str(),
        "energy" | "power" | "temperature" | "ratio" | "state" | "enum" | "quantity"
    ) {
        return Err(PyValueError::new_err(format!(
            "{surface} '{name}': unknown kind '{kind}'; the kind is one of {KIND_CHOICES}"
        )));
    }
    if kind == "power" && !parsed_unit.is_power() {
        return Err(PyValueError::new_err(format!(
            "{surface} '{name}': kind 'power' needs a power unit, not '{unit}'"
        )));
    }
    if kind == "energy" && !parsed_unit.is_energy() {
        return Err(PyValueError::new_err(format!(
            "{surface} '{name}': kind 'energy' needs an energy unit, not '{unit}'"
        )));
    }
    if parsed_unit.is_power() && kind != "power" {
        return Err(PyValueError::new_err(format!(
            "{surface} '{name}': power unit '{unit}' must be declared with kind \
             'power', not '{kind}'"
        )));
    }
    if parsed_unit.is_energy() && !matches!(kind.as_str(), "energy" | "quantity") {
        return Err(PyValueError::new_err(format!(
            "{surface} '{name}': energy unit '{unit}' must be declared with kind \
             'energy' or 'quantity', not '{kind}'"
        )));
    }
    let parsed_aggregation = match aggregation.as_deref() {
        None => match kind_default_aggregation(&kind) {
            Some(default) => default,
            None => {
                return Err(PyValueError::new_err(format!(
                    "{surface} '{name}': a quantity declares its aggregation, one of \
                     'sum', 'mean', 'last', the rule the variable holds"
                )));
            }
        },
        Some(spec) => {
            let parsed = Aggregation::from_tag(spec).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "{surface} '{name}': unknown aggregation '{spec}'; the aggregation \
                     is one of 'sum', 'mean', 'mode', 'last'"
                ))
            })?;
            let allowed = kind_allowed_aggregations(&kind);
            if !allowed.contains(&spec) {
                return Err(PyValueError::new_err(format!(
                    "{surface} '{name}': aggregation '{spec}' is not allowed for kind \
                     '{kind}'; the kind allows {}",
                    allowed.join(", ")
                )));
            }
            parsed
        }
    };
    let parsed_across_homes = match across_homes.as_deref() {
        None if kind == "quantity" => {
            return Err(PyValueError::new_err(format!(
                "{surface} '{name}': a quantity declares across_homes, one of 'sum', \
                 'mean', the rule across homes"
            )));
        }
        None => None,
        Some(spec) => {
            if kind != "quantity" {
                return Err(PyValueError::new_err(format!(
                    "{surface} '{name}': across_homes is declared only for kind \
                     'quantity', not '{kind}'"
                )));
            }
            Some(AcrossHomes::from_tag(spec).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "{surface} '{name}': unknown across_homes '{spec}'; \
                     across_homes is 'sum' or 'mean'"
                ))
            })?)
        }
    };
    let parsed_labels = match (&labels, kind.as_str()) {
        (None, "enum") => {
            return Err(PyValueError::new_err(format!(
                "{surface} '{name}': an enum declares labels, the list of strings its \
                 codes decode to"
            )));
        }
        (Some(list), "enum") if list.is_empty() => {
            return Err(PyValueError::new_err(format!(
                "{surface} '{name}': an enum's labels list is empty; a label-less \
                 enum decodes to nothing"
            )));
        }
        (None, _) => None,
        (Some(_), "enum") => labels.clone(),
        (Some(_), other) => {
            return Err(PyValueError::new_err(format!(
                "{surface} '{name}': labels are declared only for kind 'enum', not \
                 '{other}'"
            )));
        }
    };
    let parsed_sampling = match sampling.as_str() {
        "interval_mean" => Sampling::IntervalMean,
        "instant_at_start" => Sampling::InstantAtStart,
        "instant_at_end" => Sampling::InstantAtEnd,
        "interval_total" => Sampling::IntervalTotal,
        other => {
            return Err(PyValueError::new_err(format!(
                "{surface} '{name}': unknown sampling '{other}'; the sampling is one \
                 of 'interval_mean', 'instant_at_start', 'instant_at_end', 'interval_total'"
            )));
        }
    };
    let parsed_kind = match kind.as_str() {
        "energy" => VariableKind::Energy,
        "power" => VariableKind::Power,
        "temperature" => VariableKind::Temperature,
        "ratio" => VariableKind::Ratio,
        "state" => VariableKind::State,
        "enum" => {
            let declared = parsed_labels.clone().expect("an enum declares labels");
            let labels: Arc<[Arc<str>]> = declared
                .into_iter()
                .map(Arc::<str>::from)
                .collect::<Vec<_>>()
                .into();
            VariableKind::Enum {
                labels: EnumLabels::Runtime(labels),
            }
        }
        "quantity" => VariableKind::Quantity {
            across_homes: parsed_across_homes.expect("a quantity declares across_homes"),
        },
        _ => unreachable!("the kind was validated above"),
    };
    Ok(TelemetryField {
        name: Cow::Owned(name),
        unit: parsed_unit,
        kind: parsed_kind,
        aggregation: parsed_aggregation,
        sampling: parsed_sampling,
        nullable,
        description: Cow::Owned(description),
    })
}

/// The `Sampling` rule's lowercase tag. `Sampling` has no tag method of its
/// own (the schema metadata stores it by another name), so the Python
/// getter derives it here.
pub(crate) fn sampling_tag(field: &TelemetryField) -> &'static str {
    match field.sampling {
        Sampling::IntervalMean => "interval_mean",
        Sampling::InstantAtStart => "instant_at_start",
        Sampling::InstantAtEnd => "instant_at_end",
        Sampling::IntervalTotal => "interval_total",
    }
}

/// The across-homes rule a quantity declares, `None` for every other kind.
pub(crate) fn across_homes_tag(field: &TelemetryField) -> Option<&'static str> {
    match &field.kind {
        VariableKind::Quantity { across_homes } => Some(across_homes.tag()),
        _ => None,
    }
}

/// The label table an enum declares, `None` for every other kind.
pub(crate) fn enum_labels(field: &TelemetryField) -> Option<Vec<String>> {
    match &field.kind {
        VariableKind::Enum { labels } => Some(
            (0..labels.len())
                .filter_map(|code| labels.get(code).map(str::to_string))
                .collect(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(kind: &str, aggregation: Option<&str>) -> TelemetryField {
        parse(
            "telemetry field",
            "field".to_string(),
            "kW".to_string(),
            kind.to_string(),
            aggregation.map(str::to_string),
            None,
            None,
            false,
            None,
            None,
        )
        .expect("the declaration is valid")
    }

    #[test]
    fn a_defaulted_power_aggregation_is_the_effective_rule() {
        let field = parse_ok("power", None);
        assert_eq!(field.aggregation, Aggregation::Mean);
        assert_eq!(sampling_tag(&field), "interval_mean");
        assert_eq!(across_homes_tag(&field), None);
        assert_eq!(enum_labels(&field), None);
    }

    #[test]
    fn an_enum_field_reports_its_labels() {
        let field = parse(
            "telemetry field",
            "mode".to_string(),
            "code".to_string(),
            "enum".to_string(),
            None,
            None,
            None,
            false,
            Some(vec!["off".to_string(), "on".to_string()]),
            None,
        )
        .expect("an enum with labels is valid");
        assert_eq!(
            enum_labels(&field),
            Some(vec!["off".to_string(), "on".to_string()])
        );
    }

    #[test]
    fn a_quantity_field_reports_its_across_homes_rule() {
        let field = parse(
            "telemetry field",
            "flow".to_string(),
            "kg/s".to_string(),
            "quantity".to_string(),
            Some("sum".to_string()),
            Some("mean".to_string()),
            None,
            false,
            None,
            None,
        )
        .expect("a quantity with an explicit rule is valid");
        assert_eq!(across_homes_tag(&field), Some("mean"));
    }

    #[test]
    fn the_error_names_the_calling_surface() {
        let err = parse(
            "telemetry field",
            "field".to_string(),
            "furlongs".to_string(),
            "power".to_string(),
            None,
            None,
            None,
            false,
            None,
            None,
        )
        .expect_err("an unknown unit is rejected");
        assert!(err.to_string().contains("telemetry field"), "{err}");
    }
}
