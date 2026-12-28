//! Deterministic zone registry and role resolution for equipment routing.
//!
//! Equipment models that auto-route thermal contributions based on semantic
//! zone role (e.g. "Garage equipment -> garage zone") query the [`ZoneMap`]
//! rather than hardcoding integer [`ZoneId`] values. The map is populated at
//! dwelling construction from the parsed building zone list.
//!
//! Role lookup is fail-closed: [`ZoneMap::get`] answers only when exactly one
//! zone claims the role, and [`ZoneMap::require`] names the role, candidates,
//! and consumer on an ambiguous or missing lookup.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ZoneId;
use crate::zone::{Conditioning, SpaceKind, ZoneKey, ZoneMapError};

/// Semantic role of a building zone for equipment routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ZoneRole {
    /// Primary conditioned living space.
    Indoor,
    /// Attached or detached garage.
    Garage,
    /// Basement (below-grade conditioned or unconditioned space).
    Basement,
    /// Vented or unvented attic.
    Attic,
    /// Crawlspace (vented or unvented).
    Crawlspace,
    /// Outdoor environment (not a thermal zone - boundary condition).
    Outdoor,
}

impl fmt::Display for ZoneRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Indoor => write!(f, "Indoor"),
            Self::Garage => write!(f, "Garage"),
            Self::Basement => write!(f, "Basement"),
            Self::Attic => write!(f, "Attic"),
            Self::Crawlspace => write!(f, "Crawlspace"),
            Self::Outdoor => write!(f, "Outdoor"),
        }
    }
}

/// One modelled thermal zone's canonical identity and construction-time
/// metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneRecord {
    /// Dense per-dwelling zone identifier.
    pub id: ZoneId,
    /// Stable canonical zone key.
    pub key: ZoneKey,
    /// Physical kind of space the zone models.
    pub kind: SpaceKind,
    /// Whether space conditioning serves the zone.
    pub conditioning: Conditioning,
    /// Optional human-readable name; `None` for legacy single-zone inputs.
    pub display_name: Option<String>,
    /// Zone floor area [m^2], `0.0` when undeclared.
    pub floor_area_m2: f64,
    /// Additional semantic roles beyond those derived from `kind` and
    /// `conditioning`, such as a merged conditioned foundation's Basement
    /// and Crawlspace aliases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_roles: Vec<ZoneRole>,
}

impl ZoneRecord {
    /// A zone record with the required identity fields and no optional
    /// display name or declared floor area.
    #[must_use]
    pub fn new(
        id: ZoneId,
        key: impl Into<ZoneKey>,
        kind: SpaceKind,
        conditioning: Conditioning,
    ) -> Self {
        Self {
            id,
            key: key.into(),
            kind,
            conditioning,
            display_name: None,
            floor_area_m2: 0.0,
            additional_roles: Vec::new(),
        }
    }

    /// The zone's primary semantic role.
    ///
    /// A floating unconditioned indoor zone claims no role: it must be
    /// addressed explicitly by zone key or id rather than masquerading as the
    /// single conditioned indoor zone. A foundation zone claims both the
    /// Basement and Crawlspace roles; the map's role index records both while
    /// this method reports the primary one.
    #[must_use]
    pub fn role(&self) -> Option<ZoneRole> {
        match (self.kind, self.conditioning) {
            (SpaceKind::Indoor, Conditioning::Conditioned) => Some(ZoneRole::Indoor),
            (SpaceKind::Indoor, Conditioning::Unconditioned) => None,
            (SpaceKind::Attic, _) => Some(ZoneRole::Attic),
            (SpaceKind::Garage, _) => Some(ZoneRole::Garage),
            (SpaceKind::Foundation, _) => Some(ZoneRole::Basement),
        }
    }

    /// Deterministic construction-order rank for the legacy zone ordering:
    /// indoor spaces first, then attic, garage, and foundation.
    #[must_use]
    pub fn construction_rank(&self) -> u8 {
        match self.kind {
            SpaceKind::Indoor => 0,
            SpaceKind::Attic => 1,
            SpaceKind::Garage => 2,
            SpaceKind::Foundation => 3,
        }
    }

    /// Whether this zone is an indoor space, conditioned or floating.
    #[must_use]
    pub fn is_indoor(&self) -> bool {
        self.kind == SpaceKind::Indoor
    }

    /// Whether this zone is served by space conditioning.
    #[must_use]
    pub fn is_conditioned(&self) -> bool {
        self.conditioning == Conditioning::Conditioned
    }

    fn intrinsic_roles(&self) -> impl Iterator<Item = ZoneRole> {
        let mut roles = [None, None];
        match (self.kind, self.conditioning) {
            (SpaceKind::Foundation, _) => {
                roles[0] = Some(ZoneRole::Basement);
                roles[1] = Some(ZoneRole::Crawlspace);
            }
            _ => roles[0] = self.role(),
        }
        roles.into_iter().flatten()
    }

    fn role_assignments(&self) -> impl Iterator<Item = ZoneRole> {
        self.intrinsic_roles()
            .chain(self.additional_roles.iter().copied())
    }
}

/// Deterministic, append-only registry of modelled zones for one dwelling.
///
/// Records are kept sorted deterministically by `(construction rank, ZoneKey)`
/// while each record keeps its explicit `ZoneId`. Duplicate keys or ids fail
/// closed, and role lookups never overwrite earlier candidates.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ZoneRecord>", into = "Vec<ZoneRecord>")]
pub struct ZoneMap {
    records: Vec<ZoneRecord>,
    by_key: BTreeMap<ZoneKey, usize>,
    by_id: BTreeMap<ZoneId, usize>,
    by_role: BTreeMap<ZoneRole, Vec<ZoneId>>,
}

impl ZoneMap {
    /// Creates an empty `ZoneMap`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a zone record and returns its id.
    ///
    /// Fails closed when the key or id is already present: two zones may never
    /// collapse onto one identity, and an earlier role claim is never
    /// overwritten.
    pub fn insert(&mut self, mut record: ZoneRecord) -> Result<ZoneId, ZoneMapError> {
        if self.by_key.contains_key(&record.key) {
            return Err(ZoneMapError::DuplicateZoneKey { key: record.key });
        }
        if self.by_id.contains_key(&record.id) {
            return Err(ZoneMapError::DuplicateZoneId { id: record.id });
        }
        if record.additional_roles.contains(&ZoneRole::Indoor)
            && record.role() != Some(ZoneRole::Indoor)
        {
            return Err(ZoneMapError::ZoneRoleNotAllowed {
                role: ZoneRole::Indoor,
                id: record.id,
            });
        }
        record.additional_roles.sort_unstable();
        record.additional_roles.dedup();
        let id = record.id;
        let rank = record.construction_rank();
        let index = self.records.partition_point(|existing| {
            (existing.construction_rank(), existing.key.as_str()) < (rank, record.key.as_str())
        });
        for stored in self.by_key.values_mut() {
            if *stored >= index {
                *stored += 1;
            }
        }
        for stored in self.by_id.values_mut() {
            if *stored >= index {
                *stored += 1;
            }
        }
        let roles: Vec<ZoneRole> = record.role_assignments().collect();
        self.by_key.insert(record.key.clone(), index);
        self.by_id.insert(id, index);
        self.records.insert(index, record);
        for role in roles {
            let candidates = self.by_role.entry(role).or_default();
            if !candidates.contains(&id) {
                candidates.push(id);
            }
            candidates
                .sort_by_key(|candidate| self.by_id.get(candidate).copied().unwrap_or(usize::MAX));
        }
        Ok(id)
    }

    /// Associates `role` with the already-inserted zone `id` without removing
    /// or overwriting any earlier association.
    pub fn assign_role(&mut self, role: ZoneRole, id: ZoneId) -> Result<(), ZoneMapError> {
        let index = self
            .by_id
            .get(&id)
            .copied()
            .ok_or(ZoneMapError::UnknownZoneId { role, id })?;
        if role == ZoneRole::Indoor && self.records[index].role() != Some(ZoneRole::Indoor) {
            return Err(ZoneMapError::ZoneRoleNotAllowed { role, id });
        }
        if self.records[index]
            .role_assignments()
            .any(|assigned| assigned == role)
        {
            return Ok(());
        }
        self.records[index].additional_roles.push(role);
        self.records[index].additional_roles.sort_unstable();
        let candidates = self.by_role.entry(role).or_default();
        candidates.push(id);
        candidates
            .sort_by_key(|candidate| self.by_id.get(candidate).copied().unwrap_or(usize::MAX));
        Ok(())
    }

    /// Looks up the unique [`ZoneId`] for `role`.
    ///
    /// Returns `Some(id)` strictly when exactly one zone claims the role, and
    /// `None` when the role is missing or ambiguous.
    #[must_use]
    pub fn get(&self, role: ZoneRole) -> Option<ZoneId> {
        match self.by_role.get(&role).map(Vec::as_slice) {
            Some([id]) => Some(*id),
            None | Some([]) | Some([_, _, ..]) => None,
        }
    }

    /// Resolves the unique [`ZoneId`] for `role`, failing closed when the role
    /// is missing or claimed by more than one zone.
    pub fn require(&self, role: ZoneRole, consumer: &'static str) -> Result<ZoneId, ZoneMapError> {
        match self.by_role.get(&role).map(Vec::as_slice) {
            Some([id]) => Ok(*id),
            None | Some([]) => Err(ZoneMapError::MissingZoneRole { role, consumer }),
            Some(candidates) => Err(ZoneMapError::AmbiguousZoneRole {
                role,
                candidates: candidates.to_vec(),
                consumer,
            }),
        }
    }

    /// Every zone id claiming `role`, in canonical zone order.
    #[must_use]
    pub fn get_all(&self, role: ZoneRole) -> &[ZoneId] {
        self.by_role.get(&role).map_or(&[], Vec::as_slice)
    }

    /// The record registered under `key`, if any.
    #[must_use]
    pub fn zone(&self, key: &ZoneKey) -> Option<&ZoneRecord> {
        self.by_key
            .get(key)
            .and_then(|&index| self.records.get(index))
    }

    /// The id registered under `key`, if any.
    #[must_use]
    pub fn id(&self, key: &ZoneKey) -> Option<ZoneId> {
        self.zone(key).map(|record| record.id)
    }

    /// The record registered under `id`, if any.
    #[must_use]
    pub fn record(&self, id: ZoneId) -> Option<&ZoneRecord> {
        self.by_id
            .get(&id)
            .and_then(|&index| self.records.get(index))
    }

    /// Every record in canonical zone order.
    #[must_use]
    pub fn records(&self) -> &[ZoneRecord] {
        &self.records
    }

    /// Records of zones with [`Conditioning::Conditioned`].
    pub fn conditioned_zones(&self) -> impl Iterator<Item = &ZoneRecord> {
        self.records.iter().filter(|record| record.is_conditioned())
    }

    /// Records of all indoor spaces, conditioned and floating.
    pub fn indoor_zones(&self) -> impl Iterator<Item = &ZoneRecord> {
        self.records.iter().filter(|record| record.is_indoor())
    }

    /// Returns the number of registered zones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Returns `true` when no zone has been registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

impl From<ZoneMap> for Vec<ZoneRecord> {
    fn from(map: ZoneMap) -> Self {
        map.records
    }
}

impl std::convert::TryFrom<Vec<ZoneRecord>> for ZoneMap {
    type Error = ZoneMapError;

    fn try_from(records: Vec<ZoneRecord>) -> Result<Self, Self::Error> {
        let mut map = Self::new();
        for record in records {
            map.insert(record)?;
        }
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: u16, key: &str, kind: SpaceKind, conditioning: Conditioning) -> ZoneRecord {
        ZoneRecord {
            id: ZoneId(id),
            key: ZoneKey::from(key),
            kind,
            conditioning,
            display_name: None,
            floor_area_m2: 100.0,
            additional_roles: Vec::new(),
        }
    }

    #[test]
    fn empty_map_returns_none() {
        let map = ZoneMap::new();
        assert_eq!(map.get(ZoneRole::Indoor), None);
        assert_eq!(map.get(ZoneRole::Garage), None);
    }

    #[test]
    fn insert_and_retrieve() {
        let mut map = ZoneMap::new();
        assert_eq!(
            map.insert(record(
                1,
                "living",
                SpaceKind::Indoor,
                Conditioning::Conditioned
            )),
            Ok(ZoneId(1))
        );
        assert_eq!(
            map.insert(record(
                3,
                "garage",
                SpaceKind::Garage,
                Conditioning::Unconditioned
            )),
            Ok(ZoneId(3))
        );
        assert_eq!(map.get(ZoneRole::Indoor), Some(ZoneId(1)));
        assert_eq!(map.get(ZoneRole::Garage), Some(ZoneId(3)));
        assert_eq!(map.get(ZoneRole::Basement), None);
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn foundation_claims_basement_and_crawlspace_roles() {
        let mut map = ZoneMap::new();
        map.insert(record(
            2,
            "foundation",
            SpaceKind::Foundation,
            Conditioning::Unconditioned,
        ))
        .expect("unique foundation zone inserts");
        assert_eq!(map.get(ZoneRole::Basement), Some(ZoneId(2)));
        assert_eq!(map.get(ZoneRole::Crawlspace), Some(ZoneId(2)));
    }

    #[test]
    fn duplicate_key_and_duplicate_id_fail_closed() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("first insert");

        let duplicate_key = map.insert(record(
            2,
            "living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ));
        assert!(matches!(
            duplicate_key,
            Err(ZoneMapError::DuplicateZoneKey { .. })
        ));

        let duplicate_id = map.insert(record(
            1,
            "other",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ));
        assert_eq!(
            duplicate_id,
            Err(ZoneMapError::DuplicateZoneId { id: ZoneId(1) })
        );
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn ambiguous_indoor_role_fails_closed_and_names_context() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "living_a",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("first indoor zone");
        map.insert(record(
            2,
            "living_b",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("second indoor zone");

        assert_eq!(map.get(ZoneRole::Indoor), None);
        assert_eq!(map.get_all(ZoneRole::Indoor), &[ZoneId(1), ZoneId(2)]);
        let err = map
            .require(ZoneRole::Indoor, "equipment routing")
            .expect_err("ambiguous role must fail closed");
        assert_eq!(
            err,
            ZoneMapError::AmbiguousZoneRole {
                role: ZoneRole::Indoor,
                candidates: vec![ZoneId(1), ZoneId(2)],
                consumer: "equipment routing",
            }
        );
        let text = err.to_string();
        assert!(text.contains("Indoor"), "{text}");
        assert!(text.contains("equipment routing"), "{text}");
        assert!(text.contains("ZoneId(1)"), "{text}");
        assert!(text.contains("ZoneId(2)"), "{text}");
    }

    #[test]
    fn missing_role_names_role_and_consumer() {
        let map = ZoneMap::new();
        let err = map
            .require(ZoneRole::Garage, "garage lighting")
            .expect_err("missing role must fail closed");
        assert_eq!(
            err,
            ZoneMapError::MissingZoneRole {
                role: ZoneRole::Garage,
                consumer: "garage lighting",
            }
        );
        let text = err.to_string();
        assert!(text.contains("Garage"), "{text}");
        assert!(text.contains("garage lighting"), "{text}");
    }

    #[test]
    fn floating_indoor_zone_claims_no_role_but_is_listed() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("conditioned indoor zone");
        map.insert(record(
            2,
            "sunroom",
            SpaceKind::Indoor,
            Conditioning::Unconditioned,
        ))
        .expect("floating indoor zone");

        assert_eq!(map.get(ZoneRole::Indoor), Some(ZoneId(1)));
        assert_eq!(map.get_all(ZoneRole::Indoor), &[ZoneId(1)]);
        let indoor: Vec<_> = map.indoor_zones().map(|r| r.key.0.as_str()).collect();
        assert_eq!(indoor, vec!["living", "sunroom"]);
        let conditioned: Vec<_> = map.conditioned_zones().map(|r| r.key.0.as_str()).collect();
        assert_eq!(conditioned, vec!["living"]);
    }

    #[test]
    fn key_lookup_is_exact_and_case_sensitive() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "Living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("unique zone");
        assert_eq!(map.id(&ZoneKey::from("Living")), Some(ZoneId(1)));
        assert_eq!(map.zone(&ZoneKey::from("living")), None);
        assert_eq!(map.id(&ZoneKey::from("living")), None);
    }

    #[test]
    fn records_keep_canonical_order_and_round_trip_through_serde() {
        let mut map = ZoneMap::new();
        map.insert(record(
            2,
            "attic",
            SpaceKind::Attic,
            Conditioning::Unconditioned,
        ))
        .expect("insert attic");
        map.insert(record(
            1,
            "conditioned",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("insert conditioned");
        let keys: Vec<_> = map.records().iter().map(|r| r.key.0.as_str()).collect();
        assert_eq!(
            keys,
            vec!["conditioned", "attic"],
            "records sort by construction rank and key regardless of insertion order"
        );
        assert_eq!(map.get(ZoneRole::Indoor), Some(ZoneId(1)));
        assert_eq!(map.get(ZoneRole::Attic), Some(ZoneId(2)));

        let json = serde_json::to_string(&map).expect("serialize zone map");
        let back: ZoneMap = serde_json::from_str(&json).expect("deserialize zone map");
        assert_eq!(back, map);
        assert_eq!(back.get(ZoneRole::Indoor), Some(ZoneId(1)));
        assert_eq!(back.get(ZoneRole::Attic), Some(ZoneId(2)));
    }

    #[test]
    fn serialized_unsorted_records_deserialize_to_canonical_order() {
        let records = vec![
            record(2, "attic", SpaceKind::Attic, Conditioning::Unconditioned),
            record(1, "living", SpaceKind::Indoor, Conditioning::Conditioned),
        ];
        let map: ZoneMap =
            serde_json::from_value(serde_json::to_value(records).expect("serialize records"))
                .expect("deserialize zone map");
        let keys: Vec<_> = map.records().iter().map(|r| r.key.0.as_str()).collect();
        assert_eq!(keys, vec!["living", "attic"]);
    }

    #[test]
    fn floating_indoor_zone_cannot_claim_the_indoor_role() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "sunroom",
            SpaceKind::Indoor,
            Conditioning::Unconditioned,
        ))
        .expect("unique floating zone");
        assert!(
            map.assign_role(ZoneRole::Indoor, ZoneId(1)).is_err(),
            "an explicit assignment must not bypass the conditioning rule"
        );
        assert_eq!(map.get(ZoneRole::Indoor), None);

        let mut invalid = record(
            2,
            "second_sunroom",
            SpaceKind::Indoor,
            Conditioning::Unconditioned,
        );
        invalid.additional_roles.push(ZoneRole::Indoor);
        let json = serde_json::to_value(vec![invalid]).expect("serialize invalid record");
        assert!(
            serde_json::from_value::<ZoneMap>(json).is_err(),
            "deserialized records must obey the same conditioning rule"
        );
    }

    #[test]
    fn assigned_roles_round_trip_through_serde() {
        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "conditioned",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("unique conditioned zone");
        map.assign_role(ZoneRole::Basement, ZoneId(1))
            .expect("known zone");
        map.assign_role(ZoneRole::Crawlspace, ZoneId(1))
            .expect("known zone");

        let json = serde_json::to_string(&map).expect("serialize zone map");
        let back: ZoneMap = serde_json::from_str(&json).expect("deserialize zone map");
        assert_eq!(back, map);
        assert_eq!(back.get(ZoneRole::Basement), Some(ZoneId(1)));
        assert_eq!(back.get(ZoneRole::Crawlspace), Some(ZoneId(1)));
    }

    #[test]
    fn assign_role_rejects_an_unknown_zone_id() {
        let mut map = ZoneMap::new();
        assert_eq!(
            map.assign_role(ZoneRole::Garage, ZoneId(9)),
            Err(ZoneMapError::UnknownZoneId {
                role: ZoneRole::Garage,
                id: ZoneId(9),
            })
        );
        assert_eq!(map.get_all(ZoneRole::Garage), &[] as &[ZoneId]);
    }

    #[test]
    fn zone_role_display() {
        assert_eq!(ZoneRole::Indoor.to_string(), "Indoor");
        assert_eq!(ZoneRole::Garage.to_string(), "Garage");
        assert_eq!(ZoneRole::Basement.to_string(), "Basement");
        assert_eq!(ZoneRole::Attic.to_string(), "Attic");
        assert_eq!(ZoneRole::Crawlspace.to_string(), "Crawlspace");
        assert_eq!(ZoneRole::Outdoor.to_string(), "Outdoor");
    }

    #[test]
    fn is_empty_and_len() {
        let map = ZoneMap::new();
        assert!(map.is_empty());
        assert_eq!(map.len(), 0);

        let mut map = ZoneMap::new();
        map.insert(record(
            1,
            "living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("unique zone");
        assert!(!map.is_empty());
        assert_eq!(map.len(), 1);
    }
}
