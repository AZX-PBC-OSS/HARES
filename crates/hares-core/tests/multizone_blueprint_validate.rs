//! Multi-zone blueprint and sidecar validation behavior: manifest parsing,
//! per-zone bindings, design-day/geometry overrides, and multi-zone paths.

mod common;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

#[path = "multizone_blueprint_validate/manifest_bindings.rs"]
mod manifest_bindings;
#[path = "multizone_blueprint_validate/manifest_geometry.rs"]
mod manifest_geometry;
#[path = "multizone_blueprint_validate/manifest_identity.rs"]
mod manifest_identity;
#[path = "multizone_blueprint_validate/ventilation_roster.rs"]
mod ventilation_roster;

use common::{cz2a_config, project_root};
use hares_core::DwellingConfig;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use multizone_fixture::*;

/// A sidecar manifest splits the single-zone fixture into one conditioned
/// zone and one floating indoor room, with an explicit partition, doorway,
/// occupancy shares, and HVAC bindings.
fn multi_zone_manifest_config() -> DwellingConfig {
    let mut config = cz2a_config(4 * 3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='WholeVentilationFan'/>",
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        living_sunroom_manifest(27.0),
    )));
    config
}

/// Add a second whole-building fan to the two-zone HPXML fixture.
fn multi_zone_config_with_second_fan(second_fan: &str) -> DwellingConfig {
    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
        "</VentilationFan>",
        &format!("</VentilationFan>{second_fan}"),
    )));
    config
}
