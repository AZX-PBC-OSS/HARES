//! HPXML input validation and error reporting.

use std::fmt;

use chrono::{DateTime, Duration, FixedOffset};
use hares_physics::solar::{ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K, MAX_WINDOW_U_W_M2_K};
use hares_physics::units as conv;

use super::building::{Building, Window, parse_xml_document};
use super::elements::*;
use crate::hvac_rating::HvacRatingKind;
use crate::schedule::{ScheduleTimeSeries, normalize_column_name};
use crate::weather::{WeatherMeta, WeatherTimeSeries};

const MAX_LOCATION_DISTANCE_KM: f64 = 200.0;

/// The `<Overhangs>/<Depth>` sanity bound from `EPvalidator.sch`: 72 ft.
/// The multiplication matches length parsing, so exactly 72 ft stays at the bound.
const MAX_OVERHANG_DEPTH_M: f64 = 72.0 * 0.3048;

/// The `<Overhangs>/<DistanceToTopOfWindow>` sanity bound from
/// `EPvalidator.sch`: 12 ft, converted exactly as the parser converts it.
const MAX_OVERHANG_TOP_OFFSET_M: f64 = 12.0 * 0.3048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

impl ValidationError {
    #[must_use]
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationWarning {
    pub field: String,
    pub message: String,
}

impl ValidationWarning {
    #[must_use]
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ValidationWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValidationReport {
    pub errors: Vec<ValidationError>,
    pub warnings: Vec<ValidationWarning>,
}

impl ValidationReport {
    #[must_use]
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Returns true when `value` looks like a namespace URI (starts with `http://` or
/// `https://`) and does *not* belong to HPXML (`hpxmlonline.com`) or well-known
/// XML infrastructure namespaces (`w3.org`).
fn looks_like_namespace_uri(value: &str) -> bool {
    let lower = value.to_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains("hpxmlonline.com")
        && !lower.contains("w3.org")
}

/// Structural completeness check for HPXML documents (string input).
///
/// Accepts HPXML 3.x (with warning) and 4.x (silently). Rejects major
/// versions below 3 as unsupported.
pub fn validate_hpxml_schema(xml: &str) -> Result<Vec<ValidationWarning>, ValidationError> {
    let root = parse_xml_document(xml).map_err(|err| {
        ValidationError::new(
            "schema",
            format!("could not parse XML before schema checks: {err}"),
        )
    })?;
    let mut warnings = validate_hpxml_schema_node(&root)?;

    // HPXML 3.x: deprecated <EnergyFactor> usage is reported as a validation
    // warning, once per parse.
    let is_v3 = warnings.iter().any(|w| w.field == "schemaVersion");
    if is_v3 {
        let energy_factor = xml.match_indices("<EnergyFactor").count();
        let uniform_ef = xml.match_indices("<UniformEnergyFactor").count();
        if energy_factor > 0 || uniform_ef > 0 {
            warnings.push(ValidationWarning::new(
                "deprecated",
                format!(
                    "HPXML 3.x document: deprecated <EnergyFactor> count={energy_factor} \
                     vs 4.x <UniformEnergyFactor> count={uniform_ef}"
                ),
            ));
        }
    }

    Ok(warnings)
}

/// Structural completeness check for a pre-parsed HPXML document tree.
pub fn validate_hpxml_schema_node(
    root: &super::building::XmlNode,
) -> Result<Vec<ValidationWarning>, ValidationError> {
    let mut warnings = Vec::new();

    #[cfg(test)]
    super::elements::read_recorder::record(HPXML.name);
    if root.name != HPXML.name {
        return Err(ValidationError::new(
            "schema",
            format!("root element must be HPXML, found `{}`", root.name),
        ));
    }

    let version_attr = root.attrs.get("schemaVersion");
    let major_version = version_attr
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u32>().ok());

    match (version_attr, major_version) {
        (_, Some(v)) if v >= 4 => {}
        (Some(s), Some(3)) => {
            warnings.push(ValidationWarning::new(
                "schemaVersion",
                format!("HPXML {s} may have untested element paths; 4.x is recommended"),
            ));
        }
        (None, _) => {
            return Err(ValidationError::new(
                "schemaVersion",
                "schemaVersion attribute is missing",
            ));
        }
        (Some(s), _) => {
            return Err(ValidationError::new(
                "schemaVersion",
                format!("unsupported HPXML schemaVersion `{s}`; requires 3.x or 4.x"),
            ));
        }
    }

    #[cfg(feature = "observe")]
    {
        let raw_version = version_attr.map(|s| s.as_str()).unwrap_or("<missing>");
        let resolved = match major_version {
            Some(3) => "3.x",
            Some(m) if m >= 4 => "4.x",
            _ => "unknown",
        };
        tracing::info!(
            target: "observe",
            column = "hpxml_schema_version",
            schema_version_raw = raw_version,
            schema_version_resolved = resolved,
            "HPXML schema version detected"
        );
    }

    let xmlns = root
        .attrs
        .get("xmlns")
        .map(String::as_str)
        .unwrap_or_default();
    if !xmlns.contains("hpxmlonline.com") {
        return Err(ValidationError::new(
            "xmlns",
            format!("unexpected HPXML namespace `{xmlns}`"),
        ));
    }

    // Detect non-HPXML namespace URIs declared on the root element.
    //
    // The XML parser normalizes attribute keys by stripping the namespace prefix
    // (e.g. `xmlns:bsync` → `bsync`).  To detect foreign namespace declarations
    // reliably, we scan all attribute *values* for URI-looking values that do not
    // belong to HPXML, XML Schema, or XSI — the canonical small set of root-level
    // namespace attributes.
    let non_hpxml_namespaces: Vec<String> = root
        .attrs
        .iter()
        .filter(|(k, v)| {
            // The default `xmlns` key is never stripped; all other namespace
            // declarations have their prefix-stripped key.  We exclude the
            // HPXML namespace URI and well-known XML infrastructure URIs.
            *k != "xmlns" && looks_like_namespace_uri(v)
        })
        .map(|(_, v)| v.clone())
        .collect();

    #[cfg(feature = "observe")]
    {
        if !non_hpxml_namespaces.is_empty() {
            tracing::info!(
                target: "observe",
                column = "hpxml_foreign_namespaces",
                foreign_namespace_count = non_hpxml_namespaces.len(),
                foreign_namespaces = ?non_hpxml_namespaces,
                "non-HPXML namespaces detected on root element; tolerated during schema validation"
            );
        }
    }

    // HPXML §2.4 / BuildingSync audit data: a document that declares
    // non-HPXML namespaces MUST still carry the core HPXML structure.
    if !non_hpxml_namespaces.is_empty() {
        let has_building = root.path(&[&BUILDING]).is_some()
            || root.path(&[&BUILDING, &BUILDING_DETAILS]).is_some();
        let has_systems = root
            .path(&[&BUILDING, &BUILDING_DETAILS, &SYSTEMS])
            .is_some()
            || root.path(&[&BUILDING, &SYSTEMS]).is_some();
        if !has_building || !has_systems {
            let missing: Vec<&str> = {
                let mut parts = Vec::new();
                if !has_building {
                    parts.push("Building/BuildingDetails");
                }
                if !has_systems {
                    parts.push("Building/BuildingDetails/Systems");
                }
                parts
            };
            return Err(ValidationError::new(
                "schema",
                format!(
                    "non-HPXML namespaces {} present but HPXML core structure missing: {}",
                    non_hpxml_namespaces.join(", "),
                    missing.join(", "),
                ),
            ));
        }
    }

    let schema_location = root
        .attrs
        .get("schemaLocation")
        .or_else(|| root.attrs.get("xsi:schemaLocation"))
        .map(String::as_str)
        .unwrap_or_default();
    if !schema_location.is_empty() && !schema_location.contains("hpxmlonline.com") {
        return Err(ValidationError::new(
            "schemaLocation",
            format!("unexpected schemaLocation `{schema_location}`"),
        ));
    }

    // Required structural elements (present in both 3.x and 4.x)
    let required_paths: &[(&[&super::elements::HpxmlElement], &str)] = &[
        (
            &[&BUILDING, &BUILDING_DETAILS, &BUILDING_SUMMARY],
            "Building/BuildingDetails/BuildingSummary",
        ),
        (
            &[&BUILDING, &BUILDING_DETAILS, &BUILDING_SUMMARY, &SITE],
            "Building/BuildingDetails/BuildingSummary/Site",
        ),
        (
            &[
                &BUILDING,
                &BUILDING_DETAILS,
                &BUILDING_SUMMARY,
                &BUILDING_CONSTRUCTION,
                &CONDITIONED_FLOOR_AREA,
            ],
            "Building/BuildingDetails/BuildingSummary/BuildingConstruction/ConditionedFloorArea",
        ),
        (
            &[&BUILDING, &BUILDING_DETAILS, &ENCLOSURE],
            "Building/BuildingDetails/Enclosure",
        ),
    ];

    for (path, label) in required_paths {
        if root.path(path).is_none() {
            return Err(ValidationError::new(
                "schema",
                format!("missing required path {label}"),
            ));
        }
    }

    // Building/Site is required
    if root.path(&[&BUILDING, &SITE]).is_none()
        && root
            .path(&[&BUILDING, &BUILDING_DETAILS, &BUILDING_SUMMARY, &SITE])
            .is_none()
    {
        return Err(ValidationError::new(
            "schema",
            "missing required path Building/Site or Building/BuildingDetails/BuildingSummary/Site",
        ));
    }

    Ok(warnings)
}

pub fn validate_building_ranges(building: &Building) -> ValidationReport {
    let mut report = ValidationReport::default();

    for zone in &building.zones {
        if zone.kind == hares_types::SpaceKind::Indoor
            && zone.is_conditioned()
            && let Some(area_m2) = zone.floor_area_m2
            && !(20.0..=1_000.0).contains(&area_m2)
        {
            report.errors.push(ValidationError::new(
                "ConditionedFloorArea",
                format!("must be in [20, 1000] m^2, got {area_m2:.3}"),
            ));
        }
        // Validate `Building` duct-leakage domains when `validate_building_ranges`
        // is called on a `Building` (matching the HPXML parser's bounds).
        for duct in &zone.duct_systems {
            if let Some(frac) = duct.leakage_fraction
                && !(frac.is_finite() && (0.0..1.0).contains(&frac))
            {
                report.errors.push(ValidationError::new(
                    "DuctLeakage",
                    format!(
                        "duct leakage fraction must be a dimensionless value in [0, 1) \
                         (HPXML Units='Percent' is already fractional), got {frac}"
                    ),
                ));
            }
            if let Some(cfm25) = duct.leakage_cfm25
                && !(cfm25.is_finite() && cfm25 >= 0.0)
            {
                report.errors.push(ValidationError::new(
                    "DuctLeakage",
                    format!("duct leakage CFM25 must be finite and non-negative, got {cfm25}"),
                ));
            }
        }
    }

    if let Some(ach50) = building.infiltration_ach50
        && !(0.5..=30.0).contains(&ach50)
    {
        report.warnings.push(ValidationWarning::new(
            "InfiltrationACH50",
            format!("outside recommended range [0.5, 30]: {ach50:.3}"),
        ));
    }

    match super::hvac_values::extract_hvac_systems(&building.details_xml) {
        Ok(systems) if !systems.is_empty() => validate_hvac_systems(&mut report, &systems),
        // A synthetic or manually constructed `Building` carries no
        // `Systems/HVAC`; validate its scalar projections instead.
        Ok(_) => validate_hvac_scalars(&mut report, building),
        // A malformed `details_xml` on a manually constructed `Building`
        // must surface as a validation error, not a panic.
        Err(err) => report
            .errors
            .push(ValidationError::new("HVAC", err.to_string())),
    }

    if let Some(setpoint_c) = building.water_heater_setpoint_c {
        if !(40.0..=70.0).contains(&setpoint_c) {
            report.errors.push(ValidationError::new(
                "WaterHeaterSetpoint",
                format!("must be in [40, 70] C, got {setpoint_c:.3}"),
            ));
        } else if setpoint_c < 49.0 {
            report.warnings.push(ValidationWarning::new(
                "WaterHeaterSetpoint",
                format!("{setpoint_c:.3} C is below 49 C and may increase Legionella risk"),
            ));
        }
    }

    if let Some(rte) = building.battery_round_trip_efficiency
        && !(0.70..=0.99).contains(&rte)
    {
        report.errors.push(ValidationError::new(
            "BatteryRoundTripEfficiency",
            format!("must be in [0.70, 0.99], got {rte:.3}"),
        ));
    }

    if let Some(tilt) = building.pv_tilt_deg {
        if !(0.0..=90.0).contains(&tilt) {
            report.errors.push(ValidationError::new(
                "PVTilt",
                format!("must be in [0, 90] deg, got {tilt:.3}"),
            ));
        } else if tilt > 60.0 {
            report.warnings.push(ValidationWarning::new(
                "PVTilt",
                format!("high PV tilt {tilt:.3} deg (> 60)"),
            ));
        }
    }

    // Window and Skylight U-factor and SHGC: every <Window> and <Skylight>
    // must carry both a physically valid <UFactor> and <SHGC> per HPXML §6.5
    // "Windows". A silent solver-layer default produces catastrophic heat
    // transfer bias with no diagnostic, and a U-factor above the EnergyPlus
    // Simple Window Model Step 1 ceiling has no representable glass resistance.
    for win in &building.windows {
        validate_fenestration(&mut report, FenestrationKind::Window, win);
    }
    for skylight in &building.skylights {
        validate_fenestration(&mut report, FenestrationKind::Skylight, skylight);
    }

    report
}

/// Validate the scalar HVAC projections of a `Building` that carries no
/// `Systems/HVAC` in its retained `details_xml` (the synthetic and manually
/// constructed paths).
fn validate_hvac_scalars(report: &mut ValidationReport, building: &Building) {
    let (min_capacity_w, max_capacity_w) = hvac_capacity_bounds_w();
    if let Some(capacity_w) = building.hvac_capacity_w
        && !capacity_in_range(capacity_w, min_capacity_w, max_capacity_w)
    {
        report.errors.push(ValidationError::new(
            "HVACCapacity",
            format!(
                "whole-building capacity must be in [{min_capacity_w:.1}, \
                 {max_capacity_w:.1}] W (1-200 kBtu/h), got {capacity_w:.1}"
            ),
        ));
    }
    for (metric, value) in [
        (HvacRatingKind::Seer2, building.seer2),
        (HvacRatingKind::Hspf2, building.hspf2),
    ] {
        if let Some(value) = value {
            validate_hvac_efficiency(report, "whole-building", "unknown", metric, value);
        }
    }
}

/// The primary-capacity domain: 1 kBtu/h to 200 kBtu/h expressed in watts.
fn hvac_capacity_bounds_w() -> (f64, f64) {
    (
        conv::power_btu_h_to_w(1_000.0),
        conv::power_btu_h_to_w(200_000.0),
    )
}

fn capacity_in_range(value: f64, min: f64, max: f64) -> bool {
    value.is_finite() && (min..=max).contains(&value)
}

/// Validate every space-conditioning system's primary and backup capacities
/// and every raw efficiency rating it declares.
fn validate_hvac_systems(
    report: &mut ValidationReport,
    systems: &[super::hvac_values::HvacSystem],
) {
    let (min_capacity_w, max_capacity_w) = hvac_capacity_bounds_w();
    for system in systems {
        let label = system.kind.label();
        let id = system.id.as_deref().unwrap_or("unknown");
        for (axis, capacity_w) in [
            ("heating", system.heating_capacity_w),
            ("cooling", system.cooling_capacity_w),
        ] {
            let Some(capacity_w) = capacity_w else {
                continue;
            };
            if !capacity_in_range(capacity_w, min_capacity_w, max_capacity_w) {
                report.errors.push(ValidationError::new(
                    "HVACCapacity",
                    format!(
                        "{label} '{id}' {axis} capacity must be in \
                         [{min_capacity_w:.1}, {max_capacity_w:.1}] W (1-200 kBtu/h), \
                         got {capacity_w:.1}"
                    ),
                ));
            }
        }
        if let Some(capacity_w) = system.backup_heating_capacity_w
            && !capacity_in_range(capacity_w, 0.0, max_capacity_w)
        {
            report.errors.push(ValidationError::new(
                "BackupHeatingCapacity",
                format!(
                    "{label} '{id}' backup heating capacity must be in \
                     [0, {max_capacity_w:.1}] W, got {capacity_w:.1}"
                ),
            ));
        }
        for rating in &system.efficiencies {
            validate_hvac_efficiency(report, label, id, rating.metric, rating.value);
        }
    }
}

/// Validate one raw efficiency rating against its metric's sanity bounds.
/// The bounds apply to the raw HPXML value, before any `SEER2`/`HSPF2`/`EER2`
/// conversion.
fn validate_hvac_efficiency(
    report: &mut ValidationReport,
    label: &str,
    id: &str,
    metric: HvacRatingKind,
    value: f64,
) {
    use crate::hvac_rating::HvacRatingKind::*;
    let field = metric.error_field();
    let unit = metric.unit_label();
    match metric {
        Seer if !(5.0..=50.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[5, 50]");
        }
        Seer2 if !(10.0..=45.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[10, 45]");
        }
        Eer | Eer2 | Ceer if !(5.0..=35.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[5, 35]");
        }
        Hspf if !(5.0..=20.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[5, 20]");
        }
        Hspf2 if !(6.0..=20.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[6, 20]");
        }
        Cop if !(1.0..=10.0).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[1, 10]");
        }
        KwPerTon if !(0.30..=3.50).contains(&value) => {
            reject_efficiency(report, field, label, id, unit, value, "[0.30, 3.50]");
        }
        Afue if !(value.is_finite() && value > 0.0 && value <= 1.0) => {
            reject_efficiency(report, field, label, id, unit, value, "(0, 1]");
        }
        Percent => validate_hvac_percent(report, label, id, value),
        // A fixed-speed ISO 16358-1 `CSPF` is a positive seasonal efficiency
        // ratio (Wh/Wh); a non-positive or non-finite value has no physical
        // meaning and is refused at the domain boundary.
        Cspf if !(value.is_finite() && value > 0.0) => {
            reject_efficiency(report, field, label, id, unit, value, "(0, inf)");
        }
        Seer | Seer2 | Eer | Eer2 | Ceer | KwPerTon | Hspf | Hspf2 | Afue | Cop | Cspf => {}
    }
}

fn reject_efficiency(
    report: &mut ValidationReport,
    field: &'static str,
    label: &str,
    id: &str,
    unit: &str,
    value: f64,
    range: &str,
) {
    report.errors.push(ValidationError::new(
        field,
        format!("{label} '{id}' {unit} efficiency {value} must be in {range}"),
    ));
}

/// Validate a `Percent` efficiency rating.
///
/// `(0, 1]` is the conventional fraction form and is accepted silently;
/// `[20, 100]` is the percent-out-of-100 form and is accepted with a warning;
/// everything else (including the `1.2` and `10.0` typos that previously
/// divided into sub-percent fractions) is rejected.
fn validate_hvac_percent(report: &mut ValidationReport, label: &str, id: &str, value: f64) {
    if !value.is_finite() || value <= 0.0 || value > 100.0 || (value > 1.0 && value < 20.0) {
        report.errors.push(ValidationError::new(
            "HeatingEfficiency",
            format!("{label} '{id}' Percent efficiency {value} must be in (0, 1] or [20, 100]"),
        ));
    } else if value > 1.0 {
        report.warnings.push(ValidationWarning::new(
            "HeatingEfficiency",
            format!(
                "{label} '{id}' Percent efficiency {value} is in percent-out-of-100 form; \
                 normalized to {:.3}",
                value / 100.0
            ),
        ));
    }
}

/// The two fenestration surfaces that share U-factor and SHGC validation.
/// The label names the surface in diagnostics.
#[derive(Clone, Copy)]
enum FenestrationKind {
    Window,
    Skylight,
}

impl FenestrationKind {
    fn label(self) -> &'static str {
        match self {
            FenestrationKind::Window => "window",
            FenestrationKind::Skylight => "skylight",
        }
    }
}

/// Validate one window or skylight's U-factor, SHGC, and overhang dimensions.
///
/// U-factor errors on a missing, non-finite, non-positive, or above-ceiling
/// value; a value in `(ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K,
/// MAX_WINDOW_U_W_M2_K]` is representable but outside the EnergyPlus
/// flat-glazing guideline, so it warns. SHGC errors on a missing, non-finite,
/// or out-of-range value (strict HPXML `(0.0, 1.0)`).
fn validate_fenestration(report: &mut ValidationReport, kind: FenestrationKind, win: &Window) {
    let fen_type = kind.label();
    match win.u_factor_w_m2_k {
        None => report.errors.push(ValidationError::new(
            "WindowUFactor",
            format!(
                "{fen_type} '{}': <UFactor> element is required per HPXML §6.5; \
                 supply the NFRC-rated whole-product U-factor in Btu/(h·ft²·°F) \
                 or SI units",
                win.id
            ),
        )),
        Some(u) if !u.is_finite() || u <= 0.0 => report.errors.push(ValidationError::new(
            "WindowUFactor",
            format!(
                "{fen_type} '{}': <UFactor> must be a finite, positive value, got {u}",
                win.id
            ),
        )),
        Some(u) if u > MAX_WINDOW_U_W_M2_K => report.errors.push(ValidationError::new(
            "WindowUFactor",
            format!(
                "{fen_type} '{}': <UFactor> {u:.4} W/(m²·K) exceeds the EnergyPlus Simple \
                 Window Model Step 1 ceiling {MAX_WINDOW_U_W_M2_K:.6} W/(m²·K)",
                win.id
            ),
        )),
        Some(u) if u > ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K => {
            report.warnings.push(ValidationWarning::new(
                "WindowUFactor",
                format!(
                    "{fen_type} '{}': <UFactor> {u:.4} W/(m²·K) is above the EnergyPlus \
                     flat-glazing guideline {ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K:.1} W/(m²·K)",
                    win.id
                ),
            ));
        }
        Some(_) => {}
    }
    match win.shgc {
        None => report.errors.push(ValidationError::new(
            "WindowSHGC",
            format!(
                "{fen_type} '{}': <SHGC> element is required per HPXML §6.5; \
                 supply the NFRC-rated whole-product solar heat gain coefficient",
                win.id
            ),
        )),
        Some(shgc) if !(shgc.is_finite() && shgc > 0.0 && shgc < 1.0) => {
            report.errors.push(ValidationError::new(
                "WindowSHGC",
                format!(
                    "{fen_type} '{}': <SHGC> must be in the open interval (0, 1), got {shgc}",
                    win.id
                ),
            ));
        }
        Some(_) => {}
    }

    // Extreme overhang dimensions are representable but implausible, matching
    // the EPvalidator.sch bounds; warn rather than reject so an unusual but
    // intentional eave still parses.
    if let Some(overhang) = win.overhang {
        if overhang.depth_m() > MAX_OVERHANG_DEPTH_M {
            report.warnings.push(ValidationWarning::new(
                "WindowOverhang",
                format!(
                    "{fen_type} '{}': <Overhangs>/<Depth> {:.4} m exceeds the 72 ft \
                     sanity bound {MAX_OVERHANG_DEPTH_M} m",
                    win.id,
                    overhang.depth_m()
                ),
            ));
        }
        if overhang.top_offset_m() > MAX_OVERHANG_TOP_OFFSET_M {
            report.warnings.push(ValidationWarning::new(
                "WindowOverhang",
                format!(
                    "{fen_type} '{}': <Overhangs>/<DistanceToTopOfWindow> {:.4} m exceeds \
                     the 12 ft sanity bound {MAX_OVERHANG_TOP_OFFSET_M} m",
                    win.id,
                    overhang.top_offset_m()
                ),
            ));
        }
    }
}

pub fn validate_cross_inputs(
    building: &Building,
    weather_meta: &WeatherMeta,
    weather: &WeatherTimeSeries,
    schedule: &ScheduleTimeSeries,
    required_schedule_columns: &[&str],
    simulation_period: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
    // EPW timestamps, passed separately because `WeatherTimeSeries` stores
    // only hour-of-year indices. `None` when timestamps are unavailable
    // (e.g. non-EPW weather sources).
    epw_timestamps: Option<&[DateTime<FixedOffset>]>,
) -> ValidationReport {
    let mut report = ValidationReport::default();

    if let Some(warn) =
        validate_epw_location_distance(building, weather_meta, MAX_LOCATION_DISTANCE_KM)
    {
        report.warnings.push(warn);
    }

    report
        .errors
        .extend(validate_epw_dewpoint_leq_dry_bulb(weather));

    if let Some(timestamps) = epw_timestamps {
        report
            .errors
            .extend(validate_epw_time_gaps(timestamps, Duration::hours(2)));
    }

    report.errors.extend(validate_schedule_required_columns(
        schedule,
        required_schedule_columns,
    ));
    report.errors.extend(validate_schedule_no_nan(schedule));
    if let Some((start, end)) = simulation_period
        && let Some(err) = validate_schedule_temporal_coverage(schedule, start, end)
    {
        report.errors.push(err);
    }

    report
}

pub fn validate_epw_location_distance(
    building: &Building,
    weather_meta: &WeatherMeta,
    max_distance_km: f64,
) -> Option<ValidationWarning> {
    // A format without an embedded location (ResStock CSV) carries `0.0`
    // placeholders, not a real station position: there is nothing to compare
    // against, so the distance check does not apply.
    if !weather_meta.has_embedded_location {
        return None;
    }
    let (Some(lat), Some(lon)) = (building.site.latitude_deg, building.site.longitude_deg) else {
        return None;
    };

    let distance_km = haversine_km(lat, lon, weather_meta.latitude, weather_meta.longitude);
    if distance_km > max_distance_km {
        return Some(ValidationWarning::new(
            "EPWLocationDistance",
            format!(
                "EPW site is {:.2} km from HPXML site (limit {:.1} km)",
                distance_km, max_distance_km
            ),
        ));
    }

    None
}

pub fn validate_epw_dewpoint_leq_dry_bulb(weather: &WeatherTimeSeries) -> Vec<ValidationError> {
    weather
        .dew_point_c
        .iter()
        .zip(weather.dry_bulb_c.iter())
        .enumerate()
        .filter_map(|(idx, (dew, dry))| {
            if dew > dry {
                Some(ValidationError::new(
                    "EPWDewPoint",
                    format!(
                        "row {} has dew_point_c ({dew}) > dry_bulb_c ({dry})",
                        idx + 1
                    ),
                ))
            } else {
                None
            }
        })
        .collect()
}

pub fn validate_epw_time_gaps(
    timestamps: &[DateTime<FixedOffset>],
    max_gap: Duration,
) -> Vec<ValidationError> {
    if timestamps.len() < 2 {
        return Vec::new();
    }

    let mut errors = Vec::new();
    for idx in 1..timestamps.len() {
        let gap = timestamps[idx] - timestamps[idx - 1];
        if gap > max_gap {
            errors.push(ValidationError::new(
                "EPWTimeGap",
                format!(
                    "gap {} exceeds max {} between index {} ({}) and {} ({})",
                    gap,
                    max_gap,
                    idx - 1,
                    timestamps[idx - 1],
                    idx,
                    timestamps[idx]
                ),
            ));
        }
    }
    errors
}

pub fn validate_schedule_required_columns(
    schedule: &ScheduleTimeSeries,
    required_columns: &[&str],
) -> Vec<ValidationError> {
    let normalized_existing = schedule
        .column_names
        .iter()
        .map(|name| normalize_column_name(name))
        .collect::<Vec<_>>();

    let missing = required_columns
        .iter()
        .map(|name| normalize_column_name(name))
        .filter(|name| !normalized_existing.iter().any(|existing| existing == name))
        .collect::<Vec<_>>();

    if missing.is_empty() {
        Vec::new()
    } else {
        vec![ValidationError::new(
            "ScheduleRequiredColumns",
            format!("missing required columns: {}", missing.join(", ")),
        )]
    }
}

pub fn validate_schedule_no_nan(schedule: &ScheduleTimeSeries) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for (col_idx, col_name) in schedule.column_names.iter().enumerate() {
        for (row_idx, value) in schedule.columns[col_idx].iter().enumerate() {
            if value.is_nan() {
                errors.push(ValidationError::new(
                    "ScheduleNaN",
                    format!("NaN value in column `{col_name}` at row {}", row_idx + 1),
                ));
            }
        }
    }
    errors
}

pub fn validate_schedule_temporal_coverage(
    schedule: &ScheduleTimeSeries,
    simulation_start: DateTime<FixedOffset>,
    simulation_end: DateTime<FixedOffset>,
) -> Option<ValidationError> {
    if schedule.timestamps.is_empty() {
        return Some(ValidationError::new(
            "ScheduleCoverage",
            "schedule contains no timestamps",
        ));
    }

    if simulation_end <= simulation_start {
        return Some(ValidationError::new(
            "ScheduleCoverage",
            "simulation_end must be after simulation_start",
        ));
    }

    schedule
        .coverage_warning(simulation_start, simulation_end)
        .map(|warning| ValidationError::new("ScheduleCoverage", warning.message))
}

fn haversine_km(lat1_deg: f64, lon1_deg: f64, lat2_deg: f64, lon2_deg: f64) -> f64 {
    let lat1 = lat1_deg.to_radians();
    let lon1 = lon1_deg.to_radians();
    let lat2 = lat2_deg.to_radians();
    let lon2 = lon2_deg.to_radians();

    let dlat = lat2 - lat1;
    let dlon = lon2 - lon1;
    let sin_half_dlat = libm::sin(dlat / 2.0);
    let sin_half_dlon = libm::sin(dlon / 2.0);
    let a = (sin_half_dlat * sin_half_dlat)
        + libm::cos(lat1) * libm::cos(lat2) * (sin_half_dlon * sin_half_dlon);
    let c = 2.0 * libm::asin(a.sqrt());
    6_371.0 * c
}

#[cfg(test)]
mod tests {
    use super::{
        ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K, MAX_WINDOW_U_W_M2_K, ValidationWarning,
        validate_building_ranges, validate_epw_location_distance, validate_hpxml_schema,
    };
    use crate::hpxml::building::parse_building;

    const BASE_XML: &str = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Elevation units="ft">100</Elevation>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
          </Wall>
        </Walls>
        <Windows>
          <Window>
            <SystemIdentifier id="Window1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">35</Area>
            <UFactor>0.3</UFactor>
            <SHGC>0.25</SHGC>
          </Window>
        </Windows>
      </Enclosure>
      <AirInfiltration>
        <AirInfiltrationMeasurement><AirLeakage>35</AirLeakage></AirInfiltrationMeasurement>
      </AirInfiltration>
      <Systems>
        <HVAC>
          <HeatingSystem><HeatingCapacity>250</HeatingCapacity></HeatingSystem>
          <HeatPump><SEER2>9</SEER2><HSPF2>5</HSPF2></HeatPump>
        </HVAC>
        <WaterHeating><WaterHeatingSystem><HotWaterTemperature units="F">110</HotWaterTemperature></WaterHeatingSystem></WaterHeating>
      </Systems>
      <Generation>
        <Battery><RoundTripEfficiency>0.65</RoundTripEfficiency></Battery>
        <PVSystem><Tilt>75</Tilt></PVSystem>
      </Generation>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

    #[test]
    fn schema_validation_rejects_missing_required_elements() {
        let bad = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0"><Building /></HPXML>"#;
        let err = validate_hpxml_schema(bad).expect_err("schema should fail");
        assert!(err.message.contains("missing required path"));
    }

    /// The site-distance check only applies to formats that embed a real
    /// station location: a ResStock CSV's `0.0` placeholders are not a
    /// position, so no distance warning is raised.
    #[test]
    fn location_distance_is_skipped_without_an_embedded_location() {
        let xml = BASE_XML.replace(
            "<SiteType>suburban</SiteType>",
            "<Latitude>39.74</Latitude><Longitude>-104.99</Longitude>\
                 <SiteType>suburban</SiteType>",
        );
        let building = parse_building(&xml).expect("the document parses");
        let weather_meta = |has_embedded_location: bool| crate::WeatherMeta {
            location: "Weather".to_string(),
            latitude: 0.0,
            longitude: 0.0,
            timezone_offset_h: 0.0,
            elevation_m: 0.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: crate::weather::RecordLabel::IntervalEnd,
            stamp_convention: crate::weather::StampConvention::Standard,
            data_period: crate::weather::DataPeriod::complete_year(),
            has_embedded_location,
            station_wmo: None,
            dst_dates: crate::WeatherDstDates::Absent,
            pressure_source: crate::weather::PressureSource::Explicit,
            timezone_source: crate::WeatherTimezoneSource::Explicit,
        };

        assert!(
            validate_epw_location_distance(&building, &weather_meta(true), 100.0).is_some(),
            "an embedded location 0/0 far from the site raises the warning"
        );
        assert!(
            validate_epw_location_distance(&building, &weather_meta(false), 100.0).is_none(),
            "a format without an embedded location has no station to compare"
        );
    }

    #[test]
    fn schema_version_3x_accepted_with_warning() {
        let xml = BASE_XML.replace(r#"schemaVersion="4.0""#, r#"schemaVersion="3.0""#);
        let warnings = validate_hpxml_schema(&xml).expect("3.x should be accepted");
        assert!(
            warnings.iter().any(|w| w.field == "schemaVersion"),
            "3.x should produce a schemaVersion warning"
        );
    }

    /// The schema warnings a parse raises reach `Building.parse_warnings`
    /// instead of living only as tracing lines.
    #[test]
    fn hpxml_schema_warnings_reach_building() {
        let xml = BASE_XML
            .replace(r#"schemaVersion="4.0""#, r#"schemaVersion="3.0""#)
            .replace(
                "<HeatingCapacity>250</HeatingCapacity>",
                "<HeatingCapacity>40000</HeatingCapacity>",
            )
            .replace("<SEER2>9</SEER2>", "<SEER2>15</SEER2>")
            .replace("<HSPF2>5</HSPF2>", "<HSPF2>8</HSPF2>")
            .replace(
                "<RoundTripEfficiency>0.65</RoundTripEfficiency>",
                "<RoundTripEfficiency>0.85</RoundTripEfficiency>",
            );
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("3.x should parse");
        assert!(
            building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("schemaVersion")),
            "Building.parse_warnings must hold the schemaVersion warning, got {:?}",
            building.parse_warnings
        );
    }

    #[test]
    fn schema_version_3_4_accepted_with_warning() {
        let xml = BASE_XML.replace(r#"schemaVersion="4.0""#, r#"schemaVersion="3.4""#);
        let warnings = validate_hpxml_schema(&xml).expect("3.4 should be accepted");
        assert!(
            warnings.iter().any(|w| w.field == "schemaVersion"),
            "3.4 should produce a schemaVersion warning"
        );
    }

    #[test]
    fn schema_version_4_2_accepted_without_warning() {
        let xml = BASE_XML.replace(r#"schemaVersion="4.0""#, r#"schemaVersion="4.2""#);
        let warnings = validate_hpxml_schema(&xml).expect("4.2 should be accepted");
        assert!(
            warnings.is_empty(),
            "4.x should not produce warnings, got: {warnings:?}"
        );
    }

    #[test]
    fn schema_version_2x_rejected() {
        let xml = BASE_XML.replace(r#"schemaVersion="4.0""#, r#"schemaVersion="2.3""#);
        let err = validate_hpxml_schema(&xml).expect_err("2.x should be rejected");
        assert!(
            err.field == "schemaVersion",
            "error should be on schemaVersion field"
        );
    }

    #[test]
    fn schema_version_missing_rejected() {
        let xml = BASE_XML.replace(r#" schemaVersion="4.0""#, "");
        let err = validate_hpxml_schema(&xml).expect_err("missing version should be rejected");
        assert!(err.field == "schemaVersion");
        assert!(err.message.contains("missing"));
    }

    #[test]
    fn schema_version_malformed_rejected() {
        let xml = BASE_XML.replace(r#"schemaVersion="4.0""#, r#"schemaVersion="four.0""#);
        let err = validate_hpxml_schema(&xml).expect_err("malformed version should be rejected");
        assert!(err.field == "schemaVersion");
        assert!(
            err.message.contains("four.0"),
            "error should include the malformed value, got: {}",
            err.message
        );
    }

    #[test]
    fn range_validation_applies_error_warning_policy() {
        let building = parse_building(BASE_XML).expect("parse should succeed");
        let report = validate_building_ranges(&building);

        assert!(report.errors.iter().any(|e| e.field == "HVACCapacity"));
        assert!(report.errors.iter().any(|e| e.field == "SEER2"));
        assert!(report.errors.iter().any(|e| e.field == "HSPF2"));
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.field == "BatteryRoundTripEfficiency")
        );
        assert!(
            report.warnings.iter().any(
                |w| matches!(w, ValidationWarning { field, .. } if field == "InfiltrationACH50")
            )
        );
        assert!(report.warnings.iter().any(
            |w| matches!(w, ValidationWarning { field, .. } if field == "WaterHeaterSetpoint")
        ));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| matches!(w, ValidationWarning { field, .. } if field == "PVTilt"))
        );
    }

    /// `validate_building_ranges` rejects out-of-range and non-finite
    /// duct-leakage values on `zone.duct_systems`.
    #[test]
    fn validate_building_ranges_checks_duct_leakage_bounds() {
        use crate::hpxml::building::{DuctLocation, DuctSystem, DuctType};

        let duct = |leakage_fraction: Option<f64>, leakage_cfm25: Option<f64>| DuctSystem {
            id: "duct-1".to_string(),
            leakage_fraction,
            leakage_cfm25,
            insulation_r_value_m2_k_w: Some(0.5),
            effective_r_value_m2_k_w: None,
            surface_area_m2: Some(10.0),
            location: DuctLocation::OutsideConditionedSpace,
            duct_type: DuctType::Supply,
        };

        for (label, fraction, cfm25) in [
            ("fraction below zero", Some(-0.1), None),
            ("fraction one", Some(1.0), None),
            ("fraction above one", Some(12.0), None),
            ("fraction NaN", Some(f64::NAN), None),
            ("negative CFM25", None, Some(-1.0)),
            ("infinite CFM25", None, Some(f64::INFINITY)),
        ] {
            let mut building = parse_building(BASE_XML).expect("base document parses");
            building.zones[0].duct_systems = vec![duct(fraction, cfm25)];
            let report = validate_building_ranges(&building);
            assert!(
                report.errors.iter().any(|e| e.field == "DuctLeakage"),
                "{label}: a DuctLeakage error is required, got {:?}",
                report.errors
            );
        }

        let mut building = parse_building(BASE_XML).expect("base document parses");
        building.zones[0].duct_systems = vec![
            duct(Some(0.0), None),
            duct(Some(0.99), None),
            duct(None, Some(0.0)),
            duct(None, Some(250.0)),
        ];
        let report = validate_building_ranges(&building);
        assert!(
            !report.errors.iter().any(|e| e.field == "DuctLeakage"),
            "valid duct leakage must not be reported, got {:?}",
            report.errors
        );
    }

    // ---------------------------------------------------------------------------
    // BuildingSync namespace handling
    // ---------------------------------------------------------------------------

    /// An HPXML 4.0 document with a co-existing BuildingSync namespace
    /// (xmlns:bsync) alongside the HPXML default namespace.
    const BUILDINGSYNC_XML: &str = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10"
       xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
       xmlns:bsync="http://buildingsync.net/schemas/bedes-audit/2019/9"
       xsi:schemaLocation="http://hpxmlonline.com/2019/10 http://hpxmlonline.com/2019/10/HPXML.xsd"
       schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
          </Wall>
        </Walls>
        <Windows>
          <Window>
            <SystemIdentifier id="Window1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">35</Area>
            <UFactor>0.3</UFactor>
            <SHGC>0.25</SHGC>
          </Window>
        </Windows>
      </Enclosure>
      <AirInfiltration>
        <AirInfiltrationMeasurement><AirLeakage>35</AirLeakage></AirInfiltrationMeasurement>
      </AirInfiltration>
      <Systems>
        <HVAC>
          <HeatingSystem><HeatingCapacity>250</HeatingCapacity></HeatingSystem>
          <HeatPump><SEER2>9</SEER2><HSPF2>5</HSPF2></HeatPump>
        </HVAC>
        <WaterHeating><WaterHeatingSystem><HotWaterTemperature units="F">110</HotWaterTemperature></WaterHeatingSystem></WaterHeating>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

    #[test]
    fn building_sync_namespace_passes_schema_validation() {
        let warnings = validate_hpxml_schema(BUILDINGSYNC_XML)
            .expect("HPXML 4.0 + BuildingSync should validate");
        assert!(
            warnings.iter().all(|w| w.field != "xmlns"),
            "no xmlns warnings expected, got: {warnings:?}"
        );
    }

    #[test]
    fn building_sync_namespace_passes_schema_node_validation() {
        let root = super::super::building::parse_xml_document(BUILDINGSYNC_XML)
            .expect("parse should succeed");
        let warnings = super::super::validation::validate_hpxml_schema_node(&root)
            .expect("4.0 + BuildingSync should pass schema node check");
        assert!(
            warnings.iter().all(|w| w.field != "xmlns"),
            "no xmlns warnings expected, got: {warnings:?}"
        );
    }

    #[test]
    fn clean_hpxml_40_no_extra_namespaces_validates_without_false_positive() {
        // Regression guard: a clean HPXML 4.0 document (no BuildingSync)
        // must continue to validate without false positives.
        let warnings =
            validate_hpxml_schema(BASE_XML).expect("clean HPXML 4.0 should continue to validate");
        assert!(
            warnings.is_empty()
                || warnings
                    .iter()
                    .all(|w| w.field == "schemaVersion" && w.message.contains("3.x")),
            "clean HPXML 4.0 should produce no warnings (or only a 3.x deprecation warning), got: {warnings:?}"
        );
    }

    #[test]
    fn building_sync_fixture_resolves_building_properties() {
        let building = parse_building(BUILDINGSYNC_XML).expect("parse should succeed");
        let conditioned = building
            .zones
            .iter()
            .find(|z| z.kind == hares_types::SpaceKind::Indoor && z.is_conditioned())
            .expect("should have conditioned zone");
        // 1800 ft² → 167.225 m²
        let area_m2 = conditioned.floor_area_m2.expect("should have area");
        assert!(
            (area_m2 - 167.225).abs() < 0.05,
            "conditioned floor area should be ~167.2 m² from 1800 ft², got {area_m2:.3}"
        );
        // HVAC capacity: 250 BTU/h → 250 * 0.293_071_07 ≈ 73.27 W
        // (HPXML <HeatingCapacity> defaults to BTU/h when no units attribute is present)
        let cap_w = building.hvac_capacity_w.expect("should have capacity");
        assert!(
            (cap_w - 73.27).abs() < 0.1,
            "250 BTU/h should be ~73.27 W, got {cap_w:.2}"
        );
    }

    // ---------------------------------------------------------------------------
    // Window and skylight U-factor and SHGC domain bounds
    // ---------------------------------------------------------------------------

    /// Minimal valid HPXML 4.0 with one conditioned zone, one wall, one roof,
    /// and the given `<Windows>`/`<Skylights>` block. It declares no `Systems`,
    /// so `validate_building_ranges` reports only fenestration findings.
    fn fenestration_document(fenestration: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Elevation units="ft">100</Elevation>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">900</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        {fenestration}
      </Enclosure>
      <AirInfiltration>
        <AirInfiltrationMeasurement><AirLeakage>35</AirLeakage></AirInfiltrationMeasurement>
      </AirInfiltration>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn window_xml(u_factor: &str, shgc: &str) -> String {
        format!(
            r#"<Windows>
             <Window>
               <SystemIdentifier id="Window1"/>
               <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
               <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
               <Area units="ft2">35</Area>
               <UFactor units="w/m2-k">{u_factor}</UFactor>
               <SHGC>{shgc}</SHGC>
             </Window>
           </Windows>"#
        )
    }

    fn has_field_error(report: &super::ValidationReport, field: &str) -> bool {
        report.errors.iter().any(|e| e.field == field)
    }

    /// One window carrying an overhang with the given dimensions in feet.
    fn overhang_window_xml(depth_ft: f64, top_ft: f64, bottom_ft: f64) -> String {
        format!(
            r#"<Windows>
             <Window>
               <SystemIdentifier id="Window1"/>
               <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
               <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
               <Area units="ft2">35</Area>
               <UFactor units="w/m2-k">2.5</UFactor>
               <SHGC>0.25</SHGC>
               <Overhangs>
                 <Depth>{depth_ft}</Depth>
                 <DistanceToTopOfWindow>{top_ft}</DistanceToTopOfWindow>
                 <DistanceToBottomOfWindow>{bottom_ft}</DistanceToBottomOfWindow>
               </Overhangs>
             </Window>
           </Windows>"#
        )
    }

    /// U = 12 W/(m²·K) is outside the EnergyPlus Simple Window Model Step 1
    /// correlation and must fail domain validation rather than surfacing later
    /// as a negative `r_glass` physics error during dwelling construction.
    #[test]
    fn window_u_factor_above_energyplus_ceiling_is_rejected() {
        let xml = fenestration_document(&window_xml("12.0", "0.25"));
        let building = parse_building(&xml).expect("valid HPXML");
        let report = validate_building_ranges(&building);
        assert!(
            has_field_error(&report, "WindowUFactor"),
            "U=12 must fail WindowUFactor validation: {report:?}"
        );
    }

    /// The ceiling itself is representable (`r_glass == 0`); the next binary64
    /// value above it is not. Non-finite and non-positive U-factors are also
    /// rejected. Non-finite values cannot arrive through XML because the
    /// parser filters them, so the parsed window is mutated directly.
    #[test]
    fn window_u_factor_bounds_reject_nonpositive_nonfinite_and_above_ceiling() {
        let xml = fenestration_document(&window_xml("2.0", "0.25"));

        let mut at_ceiling = parse_building(&xml).expect("valid HPXML");
        at_ceiling.windows[0].u_factor_w_m2_k = Some(MAX_WINDOW_U_W_M2_K);
        let report = validate_building_ranges(&at_ceiling);
        assert!(
            !has_field_error(&report, "WindowUFactor"),
            "U at the Step 1 ceiling must be representable: {report:?}"
        );
        assert!(
            report.warnings.iter().any(|w| w.field == "WindowUFactor"),
            "the Step 1 ceiling is above the guideline and must warn: {report:?}"
        );

        for invalid in [
            MAX_WINDOW_U_W_M2_K.next_up(),
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
        ] {
            let mut building = parse_building(&xml).expect("valid HPXML");
            building.windows[0].u_factor_w_m2_k = Some(invalid);
            let report = validate_building_ranges(&building);
            assert!(
                has_field_error(&report, "WindowUFactor"),
                "U={invalid} must fail WindowUFactor validation: {report:?}"
            );
        }
    }

    /// A U-factor above the EnergyPlus flat-glazing guideline but within the
    /// Step 1 ceiling is representable, so it warns instead of erroring; the
    /// guideline value itself does not warn.
    #[test]
    fn window_u_factor_above_guideline_warns_within_ceiling() {
        let xml = fenestration_document(&window_xml("8.0", "0.25"));
        let building = parse_building(&xml).expect("valid HPXML");
        let report = validate_building_ranges(&building);
        assert!(
            !has_field_error(&report, "WindowUFactor"),
            "U=8 is representable and must not error: {report:?}"
        );
        assert!(
            report.warnings.iter().any(|w| w.field == "WindowUFactor"),
            "U=8 is above the guideline and must warn: {report:?}"
        );

        let mut at_guideline = parse_building(&xml).expect("valid HPXML");
        at_guideline.windows[0].u_factor_w_m2_k = Some(ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K);
        let report = validate_building_ranges(&at_guideline);
        assert!(
            !report.warnings.iter().any(|w| w.field == "WindowUFactor"),
            "the guideline value itself must not warn: {report:?}"
        );
    }

    /// A window that omits `<UFactor>` and `<SHGC>` is rejected on both fields.
    #[test]
    fn window_missing_u_factor_and_shgc_are_rejected() {
        let xml = fenestration_document(
            r#"<Windows>
             <Window>
               <SystemIdentifier id="Window1"/>
               <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
               <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
               <Area units="ft2">35</Area>
             </Window>
           </Windows>"#,
        );
        let building = parse_building(&xml).expect("valid HPXML");
        let report = validate_building_ranges(&building);
        assert!(
            has_field_error(&report, "WindowUFactor"),
            "a missing U-factor must be rejected: {report:?}"
        );
        assert!(
            has_field_error(&report, "WindowSHGC"),
            "a missing SHGC must be rejected: {report:?}"
        );
    }

    /// SHGC is strict HPXML `(0.0, 1.0)`: both endpoints and non-finite values
    /// are rejected.
    #[test]
    fn window_shgc_outside_open_unit_interval_is_rejected() {
        let xml = fenestration_document(&window_xml("2.0", "0.25"));
        for invalid in [0.0_f64, -0.1, 1.0, 1.5, f64::NAN] {
            let mut building = parse_building(&xml).expect("valid HPXML");
            building.windows[0].shgc = Some(invalid);
            let report = validate_building_ranges(&building);
            assert!(
                has_field_error(&report, "WindowSHGC"),
                "SHGC={invalid} must fail WindowSHGC validation: {report:?}"
            );
        }
    }

    /// Skylights share the window bounds through the explicit-kind helper and
    /// are labelled as skylights in diagnostics.
    #[test]
    fn skylight_bounds_match_window_bounds_with_skylight_label() {
        let skylight = r#"<Skylights>
             <Skylight>
               <SystemIdentifier id="Sky1"/>
               <AttachedToRoof idref="Roof1"/>
               <Area units="ft2">15</Area>
               <UFactor units="w/m2-k">12.0</UFactor>
               <SHGC>1.2</SHGC>
             </Skylight>
           </Skylights>"#;
        let building = parse_building(&fenestration_document(skylight)).expect("valid HPXML");
        let report = validate_building_ranges(&building);

        let u_error = report
            .errors
            .iter()
            .find(|e| e.field == "WindowUFactor")
            .expect("skylight U-factor error expected");
        assert!(
            u_error.message.contains("skylight 'Sky1'"),
            "the U-factor error must name the skylight: {}",
            u_error.message
        );
        let shgc_error = report
            .errors
            .iter()
            .find(|e| e.field == "WindowSHGC")
            .expect("skylight SHGC error expected");
        assert!(
            shgc_error.message.contains("skylight 'Sky1'"),
            "the SHGC error must name the skylight: {}",
            shgc_error.message
        );
    }

    /// Extreme overhang dimensions are representable but implausible, so they
    /// warn with the `WindowOverhang` field rather than rejecting the parse.
    #[test]
    fn extreme_overhang_dimensions_warn_without_rejecting() {
        // 73 ft depth and 13 ft top offset exceed the EPvalidator.sch 72 ft
        // and 12 ft bounds; the 20 ft bottom keeps a positive aperture within
        // the 8 ft ceiling.
        let xml = fenestration_document(&overhang_window_xml(73.0, 13.0, 20.0));
        let building = parse_building(&xml).expect("an extreme but representable overhang parses");
        let report = validate_building_ranges(&building);
        assert!(
            !has_field_error(&report, "WindowOverhang"),
            "extreme overhangs warn, not error: {report:?}"
        );
        let overhang_warnings: Vec<&ValidationWarning> = report
            .warnings
            .iter()
            .filter(|w| w.field == "WindowOverhang")
            .collect();
        assert_eq!(overhang_warnings.len(), 2, "{overhang_warnings:?}");
        assert!(
            overhang_warnings
                .iter()
                .any(|w| w.message.contains("Depth")),
            "one warning names the depth: {overhang_warnings:?}"
        );
        assert!(
            overhang_warnings
                .iter()
                .any(|w| w.message.contains("DistanceToTopOfWindow")),
            "one warning names the top offset: {overhang_warnings:?}"
        );
    }

    #[test]
    fn normal_overhang_dimensions_do_not_warn() {
        let xml = fenestration_document(&overhang_window_xml(2.0, 1.0, 4.0));
        let building = parse_building(&xml).expect("a normal overhang parses");
        let report = validate_building_ranges(&building);
        assert!(
            !report.warnings.iter().any(|w| w.field == "WindowOverhang"),
            "a normal overhang must not warn: {report:?}"
        );
    }

    #[test]
    fn overhang_dimensions_at_sanity_bounds_do_not_warn() {
        let xml = fenestration_document(&overhang_window_xml(72.0, 12.0, 19.0));
        let building = parse_building(&xml).expect("an overhang at both sanity bounds parses");
        let report = validate_building_ranges(&building);
        assert!(
            !report.warnings.iter().any(|w| w.field == "WindowOverhang"),
            "the bounds are exclusive warning thresholds: {report:?}"
        );
    }

    /// Domain validation warnings are forwarded into `Building.parse_warnings`
    /// (not only the tracing log), mirroring the schema-warning path.
    #[test]
    fn parse_hpxml_str_forwards_domain_validation_warnings() {
        let xml = fenestration_document(&window_xml("8.0", "0.25"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("U=8 is valid HPXML");
        let warning = building
            .parse_warnings
            .iter()
            .find(|w| w.message.contains("WindowUFactor"))
            .expect("the domain validation warning must reach Building.parse_warnings");
        assert_eq!(warning.source.as_ref(), "hpxml");
        assert_eq!(warning.step_index, None);
        assert!(
            warning.message.contains("window 'Window1'")
                && warning.message.contains("8.0000 W/(m²·K)"),
            "the forwarded warning must retain the surface and value: {}",
            warning.message
        );
    }

    // ---------------------------------------------------------------------------
    // HVAC capacity and efficiency domain bounds
    // ---------------------------------------------------------------------------

    /// A minimal valid building wrapper for a `<Systems>` block, with no
    /// windows or skylights so only HVAC findings appear.
    fn systems_document(systems_xml: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      {systems_xml}
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn report_for(systems_xml: &str) -> super::ValidationReport {
        let building = parse_building(&systems_document(systems_xml)).expect("valid document");
        validate_building_ranges(&building)
    }

    fn heating_with(capacity: &str) -> String {
        format!(
            "<Systems><HVAC><HeatingSystem><SystemIdentifier id=\"H1\"/>\
             <HeatingCapacity>{capacity}</HeatingCapacity></HeatingSystem></HVAC></Systems>"
        )
    }

    fn efficiency_report(cooling: bool, units: &str, value: &str) -> super::ValidationReport {
        let (kind, annual, id) = if cooling {
            ("CoolingSystem", "AnnualCoolingEfficiency", "C1")
        } else {
            ("HeatingSystem", "AnnualHeatingEfficiency", "H1")
        };
        report_for(&format!(
            "<Systems><HVAC><{kind}><SystemIdentifier id=\"{id}\"/>\
             <{annual}><Units>{units}</Units><Value>{value}</Value></{annual}>\
             </{kind}></HVAC></Systems>"
        ))
    }

    /// The primary capacity domain is the closed interval from 1 kBtu/h to
    /// 200 kBtu/h; both endpoints are accepted at their exact values.
    #[test]
    fn hvac_capacity_bounds_are_inclusive() {
        for capacity in ["1000", "200000"] {
            let report = report_for(&heating_with(capacity));
            assert!(
                !has_field_error(&report, "HVACCapacity"),
                "{capacity} Btu/h is on the inclusive boundary: {report:?}"
            );
        }
    }

    #[test]
    fn hvac_capacity_outside_bounds_is_rejected() {
        for capacity in ["999", "200001"] {
            let report = report_for(&heating_with(capacity));
            let error = report
                .errors
                .iter()
                .find(|e| e.field == "HVACCapacity")
                .unwrap_or_else(|| panic!("{capacity} Btu/h must be rejected: {report:?}"));
            assert!(
                error.message.contains("HeatingSystem 'H1'") && error.message.contains("heating"),
                "the capacity error must name the system kind, id and axis: {}",
                error.message
            );
        }
    }

    /// Backup capacity allows an explicit zero and rejects negatives and
    /// values above the ceiling.
    #[test]
    fn backup_capacity_bounds() {
        let backup = |capacity: &str| {
            format!(
                "<Systems><HVAC><HeatPump><SystemIdentifier id=\"HP1\"/>\
                 <BackupHeatingCapacity>{capacity}</BackupHeatingCapacity></HeatPump></HVAC></Systems>"
            )
        };
        for accepted in ["0", "200000"] {
            let report = report_for(&backup(accepted));
            assert!(
                !has_field_error(&report, "BackupHeatingCapacity"),
                "{accepted} Btu/h is on an inclusive backup boundary: {report:?}"
            );
        }
        for capacity in ["-100", "200001"] {
            let report = report_for(&backup(capacity));
            assert!(
                has_field_error(&report, "BackupHeatingCapacity"),
                "{capacity} Btu/h backup capacity must be rejected: {report:?}"
            );
        }
    }

    /// Every system is validated, so an invalid second system is caught.
    #[test]
    fn every_hvac_system_is_validated() {
        let report = report_for(
            r#"<Systems><HVAC>
                 <HeatingSystem><SystemIdentifier id="H1"/><HeatingCapacity>40000</HeatingCapacity></HeatingSystem>
                 <HeatingSystem><SystemIdentifier id="H2"/><HeatingCapacity>500</HeatingCapacity></HeatingSystem>
               </HVAC></Systems>"#,
        );
        let error = report
            .errors
            .iter()
            .find(|e| e.field == "HVACCapacity")
            .expect("the second system's capacity must be validated");
        assert!(
            error.message.contains("HeatingSystem 'H2'"),
            "the error must name the failing system: {}",
            error.message
        );
    }

    /// Every raw metric uses its own inclusive bounds, including shipped
    /// values inside the interval and values immediately outside both ends.
    #[test]
    fn raw_efficiency_bounds_cover_every_metric() {
        let cases = [
            (true, "SEER", "SEER", &["5", "42", "50"], &["4.9", "50.1"]),
            (true, "SEER2", "SEER2", &["10", "42", "45"], &["9", "45.1"]),
            (true, "EER", "EER", &["5", "8.5", "35"], &["4.9", "35.1"]),
            (true, "EER2", "EER2", &["5", "12", "35"], &["4.9", "35.1"]),
            (true, "CEER", "CEER", &["5", "10", "35"], &["4.9", "35.1"]),
            (
                true,
                "kW/ton",
                "CoolingEfficiency",
                &["0.30", "0.8", "3.50"],
                &["0.29", "3.51"],
            ),
            (false, "HSPF", "HSPF", &["5", "8.5", "20"], &["4.9", "20.1"]),
            (false, "HSPF2", "HSPF2", &["6", "18", "20"], &["5", "20.1"]),
            (false, "COP", "COP", &["1", "3.5", "10"], &["0.9", "10.1"]),
            (true, "CSPF", "CSPF", &["0.1", "5.5", "20"], &["0", "-1"]),
        ];
        for (cooling, units, field, accepted, rejected) in cases {
            for value in accepted {
                let report = efficiency_report(cooling, units, value);
                assert!(
                    !has_field_error(&report, field),
                    "{units}={value} must be accepted: {report:?}"
                );
            }
            for value in rejected {
                let report = efficiency_report(cooling, units, value);
                let error = report
                    .errors
                    .iter()
                    .find(|error| error.field == field)
                    .unwrap_or_else(|| panic!("{units}={value} must be rejected: {report:?}"));
                let id = if cooling { "C1" } else { "H1" };
                assert!(
                    error.message.contains(units) && error.message.contains(id),
                    "the error must name the unit and system: {}",
                    error.message
                );
            }
        }
    }

    /// Range checking covers every entry on every system, not only the first
    /// system or the metric selected for the legacy Building projection.
    #[test]
    fn every_efficiency_entry_on_every_system_is_validated() {
        let report = report_for(
            r#"<Systems><HVAC>
                 <CoolingSystem><SystemIdentifier id="C1"/>
                   <AnnualCoolingEfficiency><Units>SEER2</Units><Value>14</Value></AnnualCoolingEfficiency>
                 </CoolingSystem>
                 <CoolingSystem><SystemIdentifier id="C2"/>
                   <AnnualCoolingEfficiency><Units>SEER2</Units><Value>14</Value></AnnualCoolingEfficiency>
                   <AnnualCoolingEfficiency><Units>SEER</Units><Value>4</Value></AnnualCoolingEfficiency>
                 </CoolingSystem>
               </HVAC></Systems>"#,
        );
        let error = report
            .errors
            .iter()
            .find(|error| error.field == "SEER")
            .expect("the second system's non-projected SEER entry must be checked");
        assert!(error.message.contains("CoolingSystem 'C2'"), "{error}");
        assert!(!has_field_error(&report, "SEER2"), "{report:?}");
    }

    /// The `Percent` normalization warning is forwarded into
    /// `Building.parse_warnings` by `parse_hpxml_str`, not just logged.
    #[test]
    fn percent_warning_reaches_building_parse_warnings() {
        let xml = systems_document(
            r#"<Systems><HVAC><HeatingSystem><SystemIdentifier id="H1"/>
                 <AnnualHeatingEfficiency><Units>Percent</Units><Value>95</Value>
                 </AnnualHeatingEfficiency></HeatingSystem></HVAC></Systems>"#,
        );
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("Percent=95 is valid");
        assert!(
            building.parse_warnings.iter().any(|w| {
                w.message.contains("HeatingEfficiency") && w.message.contains("0.950")
            }),
            "the percent normalization warning must reach Building.parse_warnings: {:?}",
            building.parse_warnings
        );
    }

    /// `Percent` accepts the conventional fraction silently, accepts the
    /// percent-out-of-100 form with a warning, and rejects the typos that
    /// previously divided into sub-percent fractions.
    #[test]
    fn percent_efficiency_form_is_validated() {
        let heating = |value: &str| {
            format!(
                "<Systems><HVAC><HeatingSystem><SystemIdentifier id=\"H1\"/>\
                 <AnnualHeatingEfficiency><Units>Percent</Units><Value>{value}</Value>\
                 </AnnualHeatingEfficiency></HeatingSystem></HVAC></Systems>"
            )
        };

        for value in ["0.95", "1.0"] {
            let fraction = report_for(&heating(value));
            assert!(
                !has_field_error(&fraction, "HeatingEfficiency")
                    && !fraction
                        .warnings
                        .iter()
                        .any(|w| w.field == "HeatingEfficiency"),
                "{value} is conventional fraction form: {fraction:?}"
            );
        }

        for value in ["20", "95", "100"] {
            let percent = report_for(&heating(value));
            assert!(
                !has_field_error(&percent, "HeatingEfficiency"),
                "{value} is accepted in percent-out-of-100 form: {percent:?}"
            );
            assert!(
                percent
                    .warnings
                    .iter()
                    .any(|w| w.field == "HeatingEfficiency"),
                "{value} must warn with its normalized fraction: {percent:?}"
            );
        }

        for invalid in ["-1", "0.0", "1.2", "10.0", "101", "150"] {
            let report = report_for(&heating(invalid));
            assert!(
                has_field_error(&report, "HeatingEfficiency"),
                "{invalid} is neither a fraction nor a percent and must be rejected: {report:?}"
            );
        }
    }

    #[test]
    fn afue_bounds() {
        let heating = |value: &str| {
            format!(
                "<Systems><HVAC><HeatingSystem><SystemIdentifier id=\"H1\"/>\
                 <AnnualHeatingEfficiency><Units>AFUE</Units><Value>{value}</Value>\
                 </AnnualHeatingEfficiency></HeatingSystem></HVAC></Systems>"
            )
        };
        for valid in ["0.92", "1.0"] {
            assert!(!has_field_error(&report_for(&heating(valid)), "AFUE"));
        }
        for invalid in ["-0.1", "0.0", "1.5"] {
            assert!(
                has_field_error(&report_for(&heating(invalid)), "AFUE"),
                "AFUE={invalid} must be rejected"
            );
        }
    }

    /// A `Building` whose retained `details_xml` carries a malformed capacity
    /// (only reachable on a manually constructed struct, since parsing fails
    /// fast) reports a validation error rather than panicking.
    #[test]
    fn malformed_details_xml_becomes_a_validation_error() {
        let mut building =
            parse_building(&systems_document(&heating_with("40000"))).expect("valid document");
        building.details_xml = crate::hpxml::building::parse_xml_document(
            r#"<BuildingDetails><Systems><HVAC><HeatingSystem>
                 <HeatingCapacity>abc</HeatingCapacity>
               </HeatingSystem></HVAC></Systems></BuildingDetails>"#,
        )
        .expect("synthetic details parse");
        let report = validate_building_ranges(&building);
        assert!(
            has_field_error(&report, "HVAC"),
            "a malformed details tree must surface as a validation error: {report:?}"
        );
    }

    /// A full document's HVAC load fraction is parsed fail-closed: both
    /// inclusive endpoints parse, an out-of-range value fails the parse, and a
    /// `Building` carrying the same malformed tree surfaces it as a validation
    /// error naming the element.
    #[test]
    fn hvac_load_fraction_fails_closed_through_parse_and_validation() {
        let with_fraction = |fraction: &str| {
            systems_document(&format!(
                r#"<Systems><HVAC><HeatingSystem><SystemIdentifier id="H1"/>
                   <HeatingCapacity>40000</HeatingCapacity>
                   <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
                   </HeatingSystem></HVAC></Systems>"#
            ))
        };
        for accepted in ["0.0", "1.0", "0.5"] {
            crate::hpxml::parse_hpxml_str(&with_fraction(accepted))
                .unwrap_or_else(|err| panic!("fraction {accepted} must parse: {err}"));
        }
        let malformed = with_fraction("1.4");
        assert!(
            crate::hpxml::parse_hpxml_str(&malformed).is_err(),
            "an out-of-range fraction must fail the parse"
        );

        let mut building =
            parse_building(&systems_document(&heating_with("40000"))).expect("valid document");
        building.details_xml = crate::hpxml::building::parse_xml_document(
            r#"<BuildingDetails><Systems><HVAC><HeatingSystem>
                 <SystemIdentifier id="H1"/>
                 <HeatingCapacity>40000</HeatingCapacity>
                 <FractionHeatLoadServed>1.4</FractionHeatLoadServed>
               </HeatingSystem></HVAC></Systems></BuildingDetails>"#,
        )
        .expect("synthetic details parse");
        let report = validate_building_ranges(&building);
        let error = report
            .errors
            .iter()
            .find(|error| error.field == "HVAC")
            .unwrap_or_else(|| {
                panic!("the malformed fraction must be a validation error: {report:?}")
            });
        assert!(
            error.message.contains("FractionHeatLoadServed"),
            "the validation error names the element: {}",
            error.message
        );
    }

    /// Legacy load-fraction aliases retain their values through the same full
    /// document entry point production uses, on each system kind that owns
    /// the corresponding axis.
    #[test]
    fn full_document_parse_preserves_legacy_load_fraction_aliases() {
        for (systems, expected_heat, expected_cool) in [
            (
                r#"<Systems><HVAC><HeatingSystem><SystemIdentifier id="H1"/>
                     <FractionHeatingLoadServed>0.4</FractionHeatingLoadServed>
                   </HeatingSystem></HVAC></Systems>"#,
                Some(0.4),
                None,
            ),
            (
                r#"<Systems><HVAC><CoolingSystem><SystemIdentifier id="C1"/>
                     <FractionCoolingLoadServed>0.6</FractionCoolingLoadServed>
                   </CoolingSystem></HVAC></Systems>"#,
                None,
                Some(0.6),
            ),
            (
                r#"<Systems><HVAC><HeatPump><SystemIdentifier id="HP1"/>
                     <FractionHeatingLoadServed>0.7</FractionHeatingLoadServed>
                     <FractionCoolingLoadServed>0.8</FractionCoolingLoadServed>
                   </HeatPump></HVAC></Systems>"#,
                Some(0.7),
                Some(0.8),
            ),
        ] {
            let building = crate::hpxml::parse_hpxml_str(&systems_document(systems))
                .unwrap_or_else(|err| panic!("legacy load fractions must parse: {err}"));
            let extracted = super::super::hvac_values::extract_hvac_systems(&building.details_xml)
                .expect("the retained document tree remains readable");
            assert_eq!(extracted.len(), 1);
            assert_eq!(extracted[0].fraction_heat_load_served, expected_heat);
            assert_eq!(extracted[0].fraction_cool_load_served, expected_cool);
        }
    }

    /// A `Building` with no `Systems/HVAC` validates its scalar projections.
    #[test]
    fn scalar_hvac_fallback_validates_when_no_systems_exist() {
        let mut building = parse_building(&systems_document(""))
            .expect("a building with no mechanical systems parses");
        building.hvac_capacity_w = Some(100.0);
        building.seer2 = Some(9.0);
        building.hspf2 = Some(5.0);
        let report = validate_building_ranges(&building);
        assert!(has_field_error(&report, "HVACCapacity"), "{report:?}");
        assert!(has_field_error(&report, "SEER2"), "{report:?}");
        assert!(has_field_error(&report, "HSPF2"), "{report:?}");
    }
}
