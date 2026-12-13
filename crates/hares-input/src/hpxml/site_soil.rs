//! Site soil thermal property parsing.
//!
//! HPXML fixes the site's soil conductivity to `Btu/(h*ft*F)`, so the reader
//! converts declared values through
//! [`hares_physics::units::conductivity_btu_h_ft_f_to_w_m_k`] rather than
//! routing them through [`ValueKind::Conductivity`], whose absent-unit default
//! assumes `Btu*in/(h*ft^2*F)` and would understate the value twelvefold.
//! Absent declarations fall back to [`DEFAULT_SOIL_CONDUCTIVITY_W_M_K`]. The
//! site diffusivity is in `ft^2/hr` and is converted to `m^2/day` for the
//! Kusuda-Achenbach ground temperature model.

use hares_physics::ground::{DEFAULT_SOIL_CONDUCTIVITY_W_M_K, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY};
use hares_physics::units::conductivity_btu_h_ft_f_to_w_m_k;

use super::HpxmlError;
use super::building::XmlNode;
use super::elements::*;

/// One `ft^2/hr` in `m^2/day`: `(0.3048 m/ft)^2 * 24 h/day`.
const FT2_H_TO_M2_DAY: f64 = 2.229_672_96;

/// The site soil properties the slab ground model and the ground temperature
/// model read, in SI.
///
/// `conductivity_w_m_k` is `W/(m*K)`; `diffusivity_m2_per_day` is `m^2/day`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SiteSoil {
    pub conductivity_w_m_k: f64,
    pub diffusivity_m2_per_day: f64,
}

/// Read the site soil properties, defaulting an absent declaration to the
/// ANSI/RESNET/ICC 301 and OpenStudio-HPXML defaults.
///
/// `<Site><Soil><Conductivity>` takes precedence over the legacy
/// `<Site><extension><GroundConductivity>`; a present but non-positive or
/// non-finite value fails the parse naming the element rather than falling
/// through to the default.
pub(super) fn extract_site_soil(root: &XmlNode) -> Result<SiteSoil, HpxmlError> {
    let site = root.path(&[&BUILDING, &BUILDING_DETAILS, &BUILDING_SUMMARY, &SITE]);
    let soil = site.and_then(|site| site.child(&SOIL));

    let conductivity_w_m_k = if let Some(node) = soil.and_then(|soil| soil.child(&CONDUCTIVITY)) {
        let value = conductivity_btu_h_ft_f_to_w_m_k(node.text_as_f64()?);
        require_positive_soil(value, "Site/Soil/Conductivity", CONDUCTIVITY.name)?
    } else if let Some(node) = site
        .and_then(|site| site.child(&EXTENSION))
        .and_then(|extension| extension.child(&GROUND_CONDUCTIVITY))
    {
        let value = conductivity_btu_h_ft_f_to_w_m_k(node.text_as_f64()?);
        require_positive_soil(
            value,
            "Site/extension/GroundConductivity",
            GROUND_CONDUCTIVITY.name,
        )?
    } else {
        DEFAULT_SOIL_CONDUCTIVITY_W_M_K
    };

    let diffusivity_m2_per_day = match soil.and_then(|soil| soil.path(&[&EXTENSION, &DIFFUSIVITY]))
    {
        Some(node) => {
            let value = node.text_as_f64()? * FT2_H_TO_M2_DAY;
            require_positive_soil(value, "Site/Soil/extension/Diffusivity", DIFFUSIVITY.name)?
        }
        None => DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    };

    Ok(SiteSoil {
        conductivity_w_m_k,
        diffusivity_m2_per_day,
    })
}

/// Fail closed on a present but non-positive or non-finite soil property,
/// naming the element and its HPXML path.
fn require_positive_soil(
    value: f64,
    path: &'static str,
    element: &'static str,
) -> Result<f64, HpxmlError> {
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err(HpxmlError::InvalidField {
            path,
            system_kind: "Site",
            system_id: "site".to_string(),
            value_received: value.to_string(),
            reason: format!("<{element}> must be finite and greater than 0").into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::building::parse_xml_document;

    fn site(xml: &str) -> Result<SiteSoil, HpxmlError> {
        let root = parse_xml_document(&format!(
            "<HPXML><Building><BuildingDetails><BuildingSummary><Site>{xml}</Site>\
             </BuildingSummary></BuildingDetails></Building></HPXML>"
        ))
        .expect("the test document must parse");
        extract_site_soil(&root)
    }

    /// An absent soil declaration defaults to the ANSI/RESNET/ICC 301 and
    /// OpenStudio-HPXML values.
    #[test]
    fn absent_soil_uses_the_standard_defaults() {
        let soil = site("").expect("an empty site must default");
        assert_eq!(soil.conductivity_w_m_k, DEFAULT_SOIL_CONDUCTIVITY_W_M_K);
        assert_eq!(
            soil.diffusivity_m2_per_day,
            DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY
        );
    }

    /// `<Soil><Conductivity>` is in `Btu/(h*ft*F)`: 1.0 converts to
    /// 1.730734666 W/(m*K), not the 12x-smaller `ValueKind::Conductivity`
    /// reading.
    #[test]
    fn soil_conductivity_converts_from_btu_per_h_ft_f() {
        let soil = site("<Soil><Conductivity>1.0</Conductivity></Soil>")
            .expect("the soil conductivity must parse");
        assert!((soil.conductivity_w_m_k - 1.730_734_666).abs() < 1e-9);
    }

    /// `<Soil><Conductivity>` takes precedence over the legacy
    /// `<extension><GroundConductivity>`.
    #[test]
    fn soil_conductivity_prefers_the_soil_element_over_the_legacy_fallback() {
        let soil = site(
            "<Soil><Conductivity>2.0</Conductivity></Soil>\
             <extension><GroundConductivity>9.0</GroundConductivity></extension>",
        )
        .expect("the soil conductivity must parse");
        assert!((soil.conductivity_w_m_k - conductivity_btu_h_ft_f_to_w_m_k(2.0)).abs() < 1e-9);
    }

    /// The legacy `<extension><GroundConductivity>` fallback is read when no
    /// `<Soil><Conductivity>` is present.
    #[test]
    fn legacy_ground_conductivity_is_the_fallback() {
        let soil = site("<extension><GroundConductivity>1.0</GroundConductivity></extension>")
            .expect("the legacy conductivity must parse");
        assert!((soil.conductivity_w_m_k - 1.730_734_666).abs() < 1e-9);
    }

    /// `<Soil><extension><Diffusivity>` is in `ft^2/hr`:
    /// `0.02288 -> 0.051015 m^2/day`.
    #[test]
    fn soil_diffusivity_converts_from_ft2_per_hour() {
        let soil = site("<Soil><extension><Diffusivity>0.02288</Diffusivity></extension></Soil>")
            .expect("the soil diffusivity must parse");
        assert!((soil.diffusivity_m2_per_day - 0.051_015).abs() < 1e-6);
    }

    /// A non-positive conductivity fails closed naming the element rather
    /// than falling through to the default.
    #[test]
    fn non_positive_conductivity_fails_closed() {
        let err = site("<Soil><Conductivity>0</Conductivity></Soil>")
            .expect_err("a zero conductivity must fail");
        let shown = err.to_string();
        assert!(shown.contains("Conductivity"), "{shown}");
        assert!(shown.contains("greater than 0"), "{shown}");
    }

    /// A non-positive diffusivity fails closed naming the element.
    #[test]
    fn non_positive_diffusivity_fails_closed() {
        let err = site("<Soil><extension><Diffusivity>-1</Diffusivity></extension></Soil>")
            .expect_err("a negative diffusivity must fail");
        assert!(err.to_string().contains("Diffusivity"), "{err}");
    }
}
