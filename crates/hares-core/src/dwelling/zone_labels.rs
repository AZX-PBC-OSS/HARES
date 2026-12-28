//! Dwelling-owned zone labels and temperature-key cache.
//!
//! The output columns, the per-zone metrics plan, and the Python step
//! dictionaries all name a zone through the same [`ZoneLabelCache`]: one
//! derivation from the dwelling's [`ZoneMap`], held by the built dwelling so
//! the Rust and Python surfaces cannot drift apart.

use std::collections::{HashMap, HashSet};

use hares_types::{Conditioning, SpaceKind, ZoneId, ZoneKey, ZoneMap, ZoneRecord, ZoneRole};

/// The single source of truth for one modelled zone's display identity in
/// outputs and step dictionaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneLabelEntry {
    /// Dense per-dwelling zone identifier.
    pub id: ZoneId,
    /// Canonical zone key.
    pub key: ZoneKey,
    /// Display label used in output column names and zone metrics.
    pub label: String,
    /// The temperature column and Python step-dictionary key for this zone:
    /// `"Temperature - {label} (C)"`.
    pub temperature_key: String,
    /// Physical kind of space the zone models.
    pub kind: SpaceKind,
    /// The zone's declared conditioning, distinct from `served_by_hvac`.
    pub conditioning: Conditioning,
    /// The zone's primary legacy routing alias, when it claims one.
    pub legacy_alias: Option<ZoneRole>,
}

/// One modelled zone's identity, classification, and geometry as the Python
/// `Dwelling.zones` read-back exposes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ZoneSummary {
    /// Dense per-dwelling zone identifier.
    pub id: ZoneId,
    /// Canonical zone key.
    pub key: String,
    /// Display label used in output columns and step dictionaries.
    pub display_name: String,
    /// Physical kind of space the zone models.
    pub kind: SpaceKind,
    /// The zone's declared conditioning, distinct from `served_by_hvac`.
    pub conditioning: Conditioning,
    /// Declared zone floor area [m^2] across conditioned and unconditioned
    /// zones, `None` when undeclared.
    pub floor_area_m2: Option<f64>,
    /// Assembled zone air volume [m^3].
    pub volume_m3: f64,
    /// The zone's primary legacy routing alias, when it claims one.
    pub legacy_alias: Option<ZoneRole>,
}

/// Deterministic per-zone label cache derived from a building's [`ZoneMap`].
///
/// Entries are ordered by ascending [`ZoneId`] and immutable once built: the
/// zone roster is fixed at assembly. Legacy single-zone dwellings keep their
/// established `"Indoor"`, `"Attic"`, and `"Zone_N"` labels, suffixing a
/// repeated auxiliary base label with `_<zone id>` so each zone stays unique;
/// multi-zone dwellings use a unique declared display name when it cannot
/// collide with another zone's key or the aggregate `Indoor`/`Ground` columns,
/// else the canonical zone key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneLabelCache {
    entries: Vec<ZoneLabelEntry>,
}

impl ZoneLabelCache {
    /// Builds the label cache from `zone_map`.
    ///
    /// `indoor_zone` is the dwelling's primary indoor zone; `multi_zone`
    /// selects the multi-zone naming rule.
    #[must_use]
    pub fn from_zone_map(zone_map: &ZoneMap, indoor_zone: ZoneId, multi_zone: bool) -> Self {
        let mut records: Vec<&ZoneRecord> = zone_map.records().iter().collect();
        records.sort_by_key(|record| record.id);
        let labels = if multi_zone {
            multi_zone_labels(&records)
        } else {
            legacy_labels(&records, indoor_zone)
        };
        let entries = records
            .into_iter()
            .zip(labels)
            .map(|(record, label)| ZoneLabelEntry {
                id: record.id,
                key: record.key.clone(),
                temperature_key: format!("Temperature - {label} (C)"),
                label,
                kind: record.kind,
                conditioning: record.conditioning,
                legacy_alias: record.role(),
            })
            .collect();
        Self { entries }
    }

    /// Every zone's label entry in ascending [`ZoneId`] order.
    #[must_use]
    pub fn entries(&self) -> &[ZoneLabelEntry] {
        &self.entries
    }

    /// The entry for `id`, if the cache holds it.
    #[must_use]
    pub fn entry(&self, id: ZoneId) -> Option<&ZoneLabelEntry> {
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .map(|index| &self.entries[index])
    }

    /// The precomputed temperature key for `id`.
    #[must_use]
    pub fn temperature_key(&self, id: ZoneId) -> Option<&str> {
        self.entry(id).map(|entry| entry.temperature_key.as_str())
    }
}

fn legacy_label(record: &ZoneRecord, indoor_zone: ZoneId) -> String {
    hares_output::recording::legacy_zone_label(record.id, indoor_zone, Some(record.kind))
}

/// The legacy single-zone label rule with repeated auxiliary labels
/// disambiguated by zone id. Singletons keep their established `"Indoor"`,
/// `"Attic"`, and `"Zone_N"` labels verbatim.
fn legacy_labels(records: &[&ZoneRecord], indoor_zone: ZoneId) -> Vec<String> {
    let bases: Vec<String> = records
        .iter()
        .map(|record| legacy_label(record, indoor_zone))
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for base in &bases {
        *counts.entry(base.as_str()).or_default() += 1;
    }
    records
        .iter()
        .zip(&bases)
        .map(|(record, base)| {
            if counts.get(base.as_str()) == Some(&1) {
                base.clone()
            } else {
                format!("{base}_{}", record.id.0)
            }
        })
        .collect()
}

/// The multi-zone label rule: a declared display name wins only when it is
/// unique, is not a reserved aggregate column, and does not collide with
/// another zone's canonical key. Otherwise the canonical key is used; if
/// that is also taken, a deterministic `(zone N)` suffix disambiguates it.
fn multi_zone_labels(records: &[&ZoneRecord]) -> Vec<String> {
    let displays: Vec<Option<&str>> = records
        .iter()
        .map(|record| {
            record
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|display| !display.is_empty())
        })
        .collect();
    let mut display_counts: HashMap<&str, usize> = HashMap::new();
    for display in displays.iter().flatten() {
        *display_counts.entry(display).or_default() += 1;
    }
    let zone_keys: HashSet<&str> = records.iter().map(|record| record.key.as_str()).collect();
    // The aggregate Indoor and weather Ground columns are always present,
    // so neither is an eligible per-zone label.
    let mut used: HashSet<String> = HashSet::from(["Indoor".to_string(), "Ground".to_string()]);
    records
        .iter()
        .zip(displays)
        .map(|(record, display)| {
            let key = record.key.as_str();
            let display = display.filter(|display| {
                display_counts.get(display) == Some(&1)
                    && *display != "Indoor"
                    && *display != "Ground"
                    && !zone_keys.contains(display)
            });
            let mut label = display.unwrap_or(key).to_string();
            if used.contains(&label) {
                let base = format!("{key} (zone {})", record.id.0);
                label = base.clone();
                let mut suffix = 2u32;
                while used.contains(&label) {
                    label = format!("{base} #{suffix}");
                    suffix += 1;
                }
            }
            used.insert(label.clone());
            label
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        id: u16,
        key: &str,
        kind: SpaceKind,
        conditioning: Conditioning,
        display_name: Option<&str>,
    ) -> ZoneRecord {
        ZoneRecord {
            id: ZoneId(id),
            key: ZoneKey::from(key),
            kind,
            conditioning,
            display_name: display_name.map(str::to_string),
            floor_area_m2: 10.0,
            additional_roles: Vec::new(),
        }
    }

    fn map(records: Vec<ZoneRecord>) -> ZoneMap {
        let mut map = ZoneMap::new();
        for record in records {
            map.insert(record).expect("unique zone record");
        }
        map
    }

    #[test]
    fn legacy_single_zone_labels_match_output_columns() {
        let zone_map = map(vec![
            record(
                1,
                "conditioned",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                None,
            ),
            record(
                2,
                "attic",
                SpaceKind::Attic,
                Conditioning::Unconditioned,
                None,
            ),
            record(
                3,
                "foundation",
                SpaceKind::Foundation,
                Conditioning::Unconditioned,
                None,
            ),
        ]);
        let cache = ZoneLabelCache::from_zone_map(&zone_map, ZoneId(1), false);
        let labels: Vec<&str> = cache.entries().iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["Indoor", "Attic", "Zone_3"]);
        assert_eq!(
            cache.temperature_key(ZoneId(1)),
            Some("Temperature - Indoor (C)")
        );
        assert_eq!(
            cache.temperature_key(ZoneId(2)),
            Some("Temperature - Attic (C)")
        );
        assert_eq!(
            cache.temperature_key(ZoneId(3)),
            Some("Temperature - Zone_3 (C)")
        );
        assert_eq!(
            cache.entry(ZoneId(1)).map(|e| e.legacy_alias),
            Some(Some(ZoneRole::Indoor))
        );
        assert_eq!(
            cache.entry(ZoneId(2)).map(|e| e.legacy_alias),
            Some(Some(ZoneRole::Attic))
        );
    }

    #[test]
    fn legacy_single_zone_labels_disambiguate_repeated_attic_zones() {
        let zone_map = map(vec![
            record(
                1,
                "living",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                Some("Living"),
            ),
            record(
                2,
                "attic_north",
                SpaceKind::Attic,
                Conditioning::Unconditioned,
                Some("Attic North"),
            ),
            record(
                3,
                "attic_south",
                SpaceKind::Attic,
                Conditioning::Unconditioned,
                Some("Attic South"),
            ),
        ]);
        let cache = ZoneLabelCache::from_zone_map(&zone_map, ZoneId(1), false);
        assert_eq!(
            cache.temperature_key(ZoneId(1)),
            Some("Temperature - Indoor (C)")
        );
        let attic_north = cache
            .temperature_key(ZoneId(2))
            .expect("first attic zone has a temperature key");
        let attic_south = cache
            .temperature_key(ZoneId(3))
            .expect("second attic zone has a temperature key");
        assert_ne!(
            attic_north, attic_south,
            "repeated legacy attic zones must produce distinct temperature keys"
        );
    }

    #[test]
    fn multi_zone_labels_use_unique_display_names_else_keys() {
        let zone_map = map(vec![
            record(
                1,
                "living",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                Some("Living"),
            ),
            record(
                2,
                "sunroom",
                SpaceKind::Indoor,
                Conditioning::Unconditioned,
                None,
            ),
            record(
                3,
                "attic",
                SpaceKind::Attic,
                Conditioning::Unconditioned,
                Some("Living"),
            ),
        ]);
        let cache = ZoneLabelCache::from_zone_map(&zone_map, ZoneId(1), true);
        let labels: Vec<&str> = cache.entries().iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["living", "sunroom", "attic"]);
        assert_eq!(
            cache.temperature_key(ZoneId(1)),
            Some("Temperature - living (C)")
        );
        assert_eq!(cache.entry(ZoneId(2)).and_then(|e| e.legacy_alias), None);
    }

    #[test]
    fn multi_zone_labels_disambiguate_duplicate_display_names_and_reserved_keys() {
        let zone_map = map(vec![
            record(
                1,
                "living",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                Some("Living"),
            ),
            record(
                2,
                "sunroom",
                SpaceKind::Indoor,
                Conditioning::Unconditioned,
                Some("Shared"),
            ),
            record(
                3,
                "bedroom",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                Some("Shared"),
            ),
            record(
                4,
                "Indoor",
                SpaceKind::Indoor,
                Conditioning::Unconditioned,
                None,
            ),
        ]);
        let cache = ZoneLabelCache::from_zone_map(&zone_map, ZoneId(1), true);
        let labels: Vec<&str> = cache.entries().iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["Living", "sunroom", "bedroom", "Indoor (zone 4)"],
            "a unique display name wins, a duplicated one falls back to the key, and a reserved zone key is suffixed"
        );
    }

    #[test]
    fn multi_zone_labels_trim_display_names_and_fall_back_when_blank() {
        let zone_map = map(vec![
            record(
                1,
                "living",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                Some("  Living  "),
            ),
            record(
                2,
                "sunroom",
                SpaceKind::Indoor,
                Conditioning::Unconditioned,
                Some("   "),
            ),
        ]);
        let cache = ZoneLabelCache::from_zone_map(&zone_map, ZoneId(1), true);
        let labels: Vec<&str> = cache.entries().iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["Living", "sunroom"]);
    }
}
