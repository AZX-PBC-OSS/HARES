//! The site UTC offset resolved through the pinned time-zone database for a
//! real fixture site: the OCHRE sample HPXML (which declares coordinates but
//! no `Site/TimeZone/UTCOffset`) with a ResStock CSV weather file (which
//! carries no embedded location), resolved as the blueprint resolves it.
//!
//! Also covers the `tzf-rs` finder the resolver shares process-wide: the
//! low-memory `EmbeddedFinder` must stay thread-safe and must answer with the
//! same IANA names as the polygon-expanding `DefaultFinder` over the same
//! bundled dataset.

use std::path::Path;

use hares_input::{
    FieldSource, SiteLocationOverride, parse_hpxml, parse_weather, resolve_site_location,
};
use tzf_rs::{DefaultFinder, EmbeddedFinder};

/// Repo-root fixture paths, resolved the way the crate's other integration
/// tests do (`CARGO_MANIFEST_DIR` is `crates/hares-input`).
fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the crate lives in <repo>/crates/hares-input")
}

/// The resolver shares one finder through a process-wide `OnceLock` and
/// queries it from worker threads, so the embedded finder must remain
/// `Send + Sync`. Evaluated at compile time while the type is checked.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EmbeddedFinder>();
};

/// `base.xml` declares Latitude 40.01 / Longitude -105.27 and no
/// `Site/TimeZone/UTCOffset`, and the ResStock CSV supplies no offset, so the
/// tzf-rs lookup supplies it: Boulder, Colorado sits in America/Denver, whose
/// standard time is MST (UTC-7).
#[test]
fn site_offset_from_the_time_zone_database_for_a_fixture_site() {
    let building = parse_hpxml(&repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
        .expect("base.xml must parse");
    let weather =
        parse_weather(repo_root().join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"))
            .expect("the ResStock weather CSV must parse");

    let location = resolve_site_location(
        &building.site,
        &weather.meta,
        &SiteLocationOverride::default(),
    );

    assert_eq!(location.utc_offset_h, -7.0);
    assert_eq!(location.utc_offset_source, FieldSource::TimezoneLookup);
}

/// Named coordinates covering the fixture site, northern- and
/// southern-hemisphere zones, and fractional-hour-offset zones. Each entry
/// pins the exact IANA name both finders must return for the bundled dataset.
fn named_parity_points() -> Vec<(f64, f64, &'static str, &'static str)> {
    vec![
        // The real fixture site's base.xml coordinates.
        (40.01, -105.27, "America/Denver", "fixture site"),
        // Northern-hemisphere whole-hour zones.
        (51.5074, -0.1278, "Europe/London", "northern hemisphere"),
        (31.2304, 121.4737, "Asia/Shanghai", "northern hemisphere"),
        // Southern-hemisphere zones, where January is summer (DST).
        (
            -33.8688,
            151.2093,
            "Australia/Sydney",
            "southern hemisphere",
        ),
        (
            -33.4489,
            -70.6693,
            "America/Santiago",
            "southern hemisphere",
        ),
        // Fractional-hour-offset zones.
        (27.7172, 85.324, "Asia/Kathmandu", "fractional-hour offset"),
        (19.076, 72.8777, "Asia/Kolkata", "fractional-hour offset"),
        // Mid-Pacific, far from any landmass: no named zone covers it, so
        // both finders answer the dataset's Etc/GMT meridian fallback.
        (0.0, -150.0, "Etc/GMT+10", "open ocean"),
    ]
}

/// The low-memory embedded finder and the polygon-expanding default finder
/// read the same bundled dataset, so they must agree on the exact IANA name
/// for every query: the hemisphere and fractional-hour zones above, the
/// open-ocean meridian fallback, and a deterministic grid straddling a land
/// timezone border, where a one-polygon-worth of drift would surface.
#[test]
fn embedded_finder_answers_with_the_same_names_as_the_default_finder() {
    let default_finder = DefaultFinder::new();
    let embedded_finder = EmbeddedFinder::new();

    for (lat, lon, expected, label) in named_parity_points() {
        assert_eq!(
            default_finder.get_tz_name(lon, lat),
            expected,
            "DefaultFinder baseline changed for the {label} point ({lat}, {lon})"
        );
        assert_eq!(
            embedded_finder.get_tz_name(lon, lat),
            expected,
            "EmbeddedFinder diverged from the baseline for the {label} point ({lat}, {lon})"
        );
    }

    // A dense deterministic grid across a timezone border; both finders must
    // answer identically wherever the border happens to fall.
    let mut grid_zones = std::collections::BTreeSet::new();
    for lat_step in -10..=10 {
        for lon_step in -10..=10 {
            let lat = 48.6 + f64::from(lat_step) * 0.05;
            let lon = 7.6 + f64::from(lon_step) * 0.05;
            let embedded = embedded_finder.get_tz_name(lon, lat);
            assert_eq!(
                embedded,
                default_finder.get_tz_name(lon, lat),
                "EmbeddedFinder diverged from DefaultFinder on the border grid at ({lat}, {lon})"
            );
            grid_zones.insert(embedded);
        }
    }
    // The grid must still straddle a live border: a dataset update that moved
    // it inside a single zone would leave the comparison above vacuous.
    assert!(
        grid_zones.len() > 1,
        "the border grid resolved only {grid_zones:?}; recentre it on a live timezone border"
    );
}
