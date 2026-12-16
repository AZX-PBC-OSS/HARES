//! Shared telemetry map type used by equipment and external integrations.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use hashbrown::HashTable;
use rustc_hash::FxHasher;
use serde::de::{self, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeTupleStruct};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Equipment telemetry payload represented as scalar channels.
///
/// The storage is a shared [`TelemetrySchema`] (the registered key set and a
/// dense index into it) paired with a dense `values` vector: `values[i]` is
/// the current value of `schema.keys[i]`, so a lookup resolves the key to an
/// index once and a write is a bounds-checked store, never a per-write
/// SipHash of the key. A snapshot through [`Telemetry::clone_from`] shares
/// the schema `Arc` and copies only the `f64` values.
///
/// The non-finite latch records the `(key, value)` of the first non-finite
/// write this map saw. Non-finite writes are rejected uniformly in every
/// build profile (reject, latch, log, continue) so the behavior never
/// depends on the build; the value is latched but deliberately never stored
/// in the map.
///
/// The unknown-key latch records the name of the first key a `set` call saw
/// that was never pre-populated via `insert()`. Like the non-finite latch it
/// is a wiring fault recorded for the step-end check.
///
/// The sealed set marks a map built (and sealed) from typed declarations via
/// [`Telemetry::from_fields`]: a sealed map rejects `insert` of a new key
/// exactly like a `set` of an unregistered one, latching the key so the
/// owner's next step-end check fails the run. The seal is not serialised: a
/// restored map's keys are the declarations' anyway.
///
/// The registration lifecycle is the contract. Init registers the owner's
/// config-determined keys (`insert`, or the declarations of
/// [`Telemetry::from_fields`], which also seal the map); a channel whose
/// registration is itself state is admitted lazily by its first registering
/// write ([`Telemetry::set_or_register`]). A withdrawal either clears the
/// value for the step and keeps the registration ([`Telemetry::remove`]'s
/// NaN marker, the key set unchanged) or drops the registration itself
/// ([`Telemetry::unregister`], the key set loses the name). A registering
/// write re-admits a withdrawn registration: on a sealed map the surviving
/// declaration admits it, and a plain `set` of a withdrawn declared key
/// latches as unknown until it does. Binary codecs preserve withdrawn NaN
/// slots and non-finite latches, while JSON checkpoints require every
/// channel to be finite and unlatched (JSON has no NaN or Infinity encoding,
/// so checkpoint serialization fails closed rather than emitting unreadable
/// `null` values). Deserialization reads the channel map through `HashMap`
/// and does not preserve registration order (equality and `Debug` are
/// order-independent).
///
/// The dwelling turns a latched telemetry into a run failure (a
/// `HaresError` naming the owner and the key); that dwelling check is the
/// only enforcement, and it is always on. The latches join the derived
/// traits naturally: a latched map differs from a clean one, and that is
/// correct. The unknown-key latch carries no simulation state, so it is not
/// serialized.
///
/// `Clone` is hand-written: the derived `clone_from` would run `*self =
/// source.clone()`, reallocating the value vector on a per-step snapshot.
/// The hand-written `clone_from` copies the values in place when both maps
/// share the same schema `Arc` (the steady state) and otherwise adopts the
/// source's schema and reuses the destination's value capacity.
pub struct Telemetry {
    schema: Arc<TelemetrySchema>,
    values: Vec<f64>,
    non_finite_latch: Option<(String, f64)>,
    unknown_key_latch: Option<String>,
    sealed: Option<Arc<HashSet<String>>>,
}

/// The registered key set and its dense index, shared by every `Telemetry`
/// clone that has not structurally mutated.
///
/// `id` is a monotonic generation: every structural mutation (a new key, a
/// successful `unregister`, a non-empty `clear`) assigns a fresh value even
/// when this schema is uniquely owned, so a [`TelemetrySlot`] or
/// [`TelemetrySlotCache`] minted against one generation can never silently
/// address a different key after a forked clone mutates.
///
/// `keys` is the registration order; `values` in the owning [`Telemetry`] is
/// parallel to it. `index` maps a key's deterministic hash to its index in
/// `keys` via `hashbrown::HashTable`.
pub struct TelemetrySchema {
    id: u64,
    keys: Vec<Cow<'static, str>>,
    index: HashTable<usize>,
}

/// A resolved `(schema generation, dense index)` pair for one telemetry key.
///
/// Minted by [`Telemetry::slot`]; [`Telemetry::set_slot`] accepts it only
/// while its `schema_id` still matches the map's schema, so a slot resolved
/// before a structural mutation is rejected rather than writing the wrong
/// key's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetrySlot {
    /// The [`TelemetrySchema::id`] the slot was resolved against.
    pub schema_id: u64,
    /// The dense index into the schema's `keys`/values.
    pub index: usize,
}

/// A per-key lookup cache for one [`Telemetry`].
///
/// A producer or consumer holds one cache per key it reads or writes
/// repeatedly and refreshes it through [`TelemetrySlotCache::get`],
/// [`Telemetry::set_cached`], [`Telemetry::set_existing_cached`] or
/// [`Telemetry::try_set_cached`]. The cache
/// records both a hit (the dense index) and a miss (`None`), so a cached
/// read of a permanently absent key costs one hash and then nothing. Write
/// fallbacks follow each method's contract. A schema change (lazy
/// registration, `unregister`, `load_state`) invalidates the cache by the
/// generation mismatch alone. `schema_id == 0` is the uninitialised
/// sentinel (no live schema ever carries it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetrySlotCache {
    schema_id: u64,
    slot: Option<usize>,
}

/// The first live schema generation. `0` is reserved for
/// [`TelemetrySlotCache`]'s uninitialised sentinel and the singleton empty
/// schema carries `1`.
static NEXT_SCHEMA_ID: AtomicU64 = AtomicU64::new(2);

/// The generation of the singleton empty schema (see [`Telemetry::new`]).
const EMPTY_SCHEMA_ID: u64 = 1;

/// The one shared empty schema: every fresh map points at it, so
/// `clone_from` between two empty maps takes the `Arc::ptr_eq` fast path
/// and a fresh `Telemetry::new()` allocates nothing.
static EMPTY_SCHEMA: LazyLock<Arc<TelemetrySchema>> =
    LazyLock::new(|| Arc::new(TelemetrySchema::empty()));

/// The next schema generation. Every structural mutation takes a fresh one,
/// including a mutation of a uniquely owned schema, so a cache or slot from
/// any earlier generation is rejected.
fn next_schema_id() -> u64 {
    NEXT_SCHEMA_ID.fetch_add(1, Ordering::Relaxed)
}

impl TelemetrySlotCache {
    /// Reads `key` through the cache, refreshing it once when the map's
    /// schema generation changed.
    ///
    /// On a generation match the cached dense index (or cached miss) answers
    /// in O(1) with no key hashing; a withdrawn channel reads `None`. On a
    /// mismatch the cache re-resolves `key` against the current schema and
    /// caches both the new generation and the result, so a permanently
    /// absent key costs one lookup and then nothing.
    #[inline]
    #[must_use]
    pub fn get(&mut self, telemetry: &Telemetry, key: &str) -> Option<f64> {
        if self.schema_id != telemetry.schema.id {
            self.schema_id = telemetry.schema.id;
            self.slot = telemetry.schema.slot(key);
        }
        match self.slot.map(|index| telemetry.values[index]) {
            Some(value) if value.is_nan() => None,
            Some(value) => {
                debug_assert!(
                    value.is_finite(),
                    "TelemetrySlotCache::get found non-finite value {value} for key '{key}'"
                );
                Some(value)
            }
            None => None,
        }
    }
}

/// Deterministic FxHash of the key's bytes via `rustc_hash::FxHasher`.
fn hash_key(key: &str) -> u64 {
    let mut hasher = FxHasher::default();
    key.hash(&mut hasher);
    hasher.finish()
}

impl TelemetrySchema {
    /// The singleton empty schema: no keys and an empty index table that
    /// allocates nothing.
    fn empty() -> Self {
        Self {
            id: EMPTY_SCHEMA_ID,
            keys: Vec::new(),
            index: HashTable::new(),
        }
    }

    /// A fresh empty schema pre-sized for `capacity` keys so the registering
    /// inserts that follow do not rehash.
    fn with_capacity(capacity: usize) -> Self {
        Self {
            id: next_schema_id(),
            keys: Vec::with_capacity(capacity),
            index: HashTable::with_capacity(capacity),
        }
    }

    /// The schema's generation. Every structural mutation assigns a fresh
    /// value; see [`TelemetrySchema`].
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The dense index of `key`, or `None` when it is not registered.
    fn slot(&self, key: &str) -> Option<usize> {
        self.index
            .find(hash_key(key), |&index| self.keys[index].as_ref() == key)
            .copied()
    }

    /// Registers `key` and returns its dense index.
    fn insert_key(&mut self, key: Cow<'static, str>) -> usize {
        let index = self.keys.len();
        let hash = hash_key(key.as_ref());
        self.keys.push(key);
        let keys = &self.keys;
        self.index
            .insert_unique(hash, index, |&i| hash_key(keys[i].as_ref()));
        index
    }

    /// Rebuilds the index table from `keys` after a `swap_remove` shifted
    /// the dense indices.
    fn rebuild_index(&mut self) {
        self.index.clear();
        let keys = &self.keys;
        for index in 0..keys.len() {
            let hash = hash_key(keys[index].as_ref());
            self.index
                .insert_unique(hash, index, |&i| hash_key(keys[i].as_ref()));
        }
    }
}

impl Clone for TelemetrySchema {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            keys: self.keys.clone(),
            index: self.index.clone(),
        }
    }
}

impl Telemetry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            schema: Arc::clone(&EMPTY_SCHEMA),
            values: Vec::new(),
            non_finite_latch: None,
            unknown_key_latch: None,
            sealed: None,
        }
    }

    /// A fresh map whose schema index table and value vector are pre-sized
    /// for `capacity` keys, so the registering inserts that follow do not
    /// rehash or regrow.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        if capacity == 0 {
            return Self::new();
        }
        Self {
            schema: Arc::new(TelemetrySchema::with_capacity(capacity)),
            values: Vec::with_capacity(capacity),
            non_finite_latch: None,
            unknown_key_latch: None,
            sealed: None,
        }
    }

    /// Builds a sealed telemetry map from typed declarations: exactly the
    /// declared keys are registered, and the map is sealed against `insert`
    /// of any key the declarations omit (an undeclared key latches like a
    /// `set` of one, failing the owner's step-end check).
    ///
    /// Every built-in and test actor builds its telemetry this way, so an
    /// actor's observable channels are exactly its declarations.
    #[must_use]
    pub fn from_fields(fields: &[crate::output::TelemetryField]) -> Self {
        let mut telemetry = Self::with_capacity(fields.len());
        let mut sealed = HashSet::with_capacity(fields.len());
        for field in fields {
            telemetry.insert(field.name.clone(), 0.0);
            sealed.insert(field.name.to_string());
        }
        telemetry.sealed = Some(Arc::new(sealed));
        telemetry
    }

    /// The schema this map's channels are registered in, carrying the
    /// current generation. The generation is also observable through
    /// [`Telemetry::slot`]'s [`TelemetrySlot::schema_id`]; this accessor is
    /// the direct read for logging and cache-staleness diagnosis.
    #[must_use]
    pub fn schema(&self) -> &TelemetrySchema {
        &self.schema
    }

    /// Whether the map was built from typed declarations and is sealed
    /// against `insert` of new keys.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.sealed.is_some()
    }

    /// The sealed key set, when the map is sealed.
    #[must_use]
    pub fn sealed_keys(&self) -> Option<&HashSet<String>> {
        self.sealed.as_deref()
    }

    /// The current raw value of `key`, including a withdrawn NaN marker.
    fn raw_get(&self, key: &str) -> Option<f64> {
        self.schema.slot(key).map(|index| self.values[index])
    }

    /// Registers `key` (or updates it in place) and returns the previous raw
    /// value, including a withdrawn NaN marker.
    ///
    /// A non-finite `value` is rejected, latched and logged, leaving the map
    /// untouched; a new key on a sealed map is rejected the same way. On a
    /// structural insert the schema takes a fresh generation, so a stale
    /// [`TelemetrySlot`] or [`TelemetrySlotCache`] is invalidated.
    pub fn insert(&mut self, key: impl Into<Cow<'static, str>>, value: f64) -> Option<f64> {
        let key = key.into();
        if !value.is_finite() {
            tracing::error!(
                key = %key,
                value,
                "Telemetry::insert rejected non-finite value"
            );
            let previous = self.raw_get(key.as_ref());
            // The first bad write is the diagnosis: never overwrite an
            // existing latch with a later rejection.
            if self.non_finite_latch.is_none() {
                self.non_finite_latch = Some((key.into_owned(), value));
            }
            return previous;
        }
        let undeclared_on_sealed = self
            .sealed
            .as_ref()
            .is_some_and(|sealed| !sealed.contains(key.as_ref()));
        if undeclared_on_sealed {
            tracing::error!(
                key = %key,
                "Telemetry::insert called with undeclared key on a sealed \
                 map; declare the key in the owner's output_variables"
            );
            let previous = self.raw_get(key.as_ref());
            // A sealed map rejects a new key exactly like `set` does:
            // the write is dropped and the first unknown key latches.
            if self.unknown_key_latch.is_none() {
                self.unknown_key_latch = Some(key.into_owned());
            }
            return previous;
        }
        if let Some(index) = self.schema.slot(key.as_ref()) {
            let previous = self.values[index];
            self.values[index] = value;
            return Some(previous);
        }
        let index = {
            let schema = Arc::make_mut(&mut self.schema);
            let index = schema.insert_key(key);
            schema.id = next_schema_id();
            index
        };
        debug_assert_eq!(
            index,
            self.values.len(),
            "the dense schema index and the value vector must stay parallel"
        );
        self.values.push(value);
        None
    }

    /// Write a channel the owner registers lazily: the value updates the
    /// registered slot in place (never allocating), and an unregistered
    /// key registers through [`Self::insert`], whose finite-rejection and
    /// sealed-map rules apply to the registration exactly as they do to
    /// the by-value insert. A key registered this way keeps the
    /// registered-from-then-on timeline its owner's contract states (a
    /// lazily written channel's output cell reads null until its first
    /// write), and the steady state pays nothing for the write: the
    /// fresh key's allocation is the registration's, paid once per run, not
    /// the write's, paid per step.
    ///
    /// # Errors
    ///
    /// Never: a rejected write (non-finite value, sealed map) behaves
    /// exactly as [`Self::insert`]'s rejection does.
    pub fn set_or_register(&mut self, key: &str, value: f64) {
        if value.is_finite()
            && let Some(index) = self.schema.slot(key)
        {
            self.values[index] = value;
            return;
        }
        self.insert(key.to_string(), value);
    }

    /// Update an existing key's value without allocating.
    ///
    /// All keys must be pre-populated via `insert()` at init time.
    /// Missing keys are a logic error: the write is dropped, the first
    /// unknown key is latched (see [`Self::unknown_key_latch`]), and an
    /// error is logged. The dwelling turns a latched unknown key into a
    /// run failure naming the equipment and the key; that check is
    /// unconditional.
    ///
    /// Non-finite values are rejected uniformly in every build profile: the
    /// write is dropped, the map is untouched, the first rejection is
    /// latched (see [`Self::non_finite_latch`]), and an error is logged.
    #[inline]
    pub fn set(&mut self, key: &str, value: f64) {
        if !value.is_finite() {
            self.reject_non_finite(key, value);
            return;
        }
        if let Some(index) = self.schema.slot(key) {
            self.values[index] = value;
        } else {
            self.reject_unknown_key(key);
        }
    }

    #[cold]
    #[inline(never)]
    fn reject_non_finite(&mut self, key: &str, value: f64) {
        if self.non_finite_latch.is_none() {
            self.non_finite_latch = Some((key.to_string(), value));
        }
        tracing::error!(
            key = %key,
            value,
            "Telemetry::set rejected non-finite value"
        );
    }

    #[cold]
    #[inline(never)]
    fn reject_unknown_key(&mut self, key: &str) {
        // The first bad write is the diagnosis: never overwrite an
        // existing latch with a later rejection.
        if self.unknown_key_latch.is_none() {
            self.unknown_key_latch = Some(key.to_string());
        }
        tracing::error!(
            key = %key,
            "Telemetry::set called with unknown key; pre-populate via insert() at init"
        );
    }

    /// Resolves `key` to a generation-tagged slot, or `None` when it is not
    /// registered. The slot is accepted by [`Self::set_slot`] only while the
    /// schema's generation is unchanged.
    #[must_use]
    pub fn slot(&self, key: &str) -> Option<TelemetrySlot> {
        self.schema.slot(key).map(|index| TelemetrySlot {
            schema_id: self.schema.id,
            index,
        })
    }

    /// Writes `value` to a resolved slot, returning `true` when the write
    /// was applied.
    ///
    /// Returns `false` when the slot's generation no longer matches the
    /// map's schema, when its index is out of bounds, or when `value` is
    /// non-finite: the caller then falls back to [`Self::set`] (or
    /// [`Self::set_or_register`]) with the real key name, so the rejection
    /// path latches and logs exactly as it always did. Never panics on a
    /// stale or foreign slot.
    #[inline]
    #[must_use]
    pub fn set_slot(&mut self, slot: TelemetrySlot, value: f64) -> bool {
        if slot.schema_id != self.schema.id || slot.index >= self.values.len() || !value.is_finite()
        {
            return false;
        }
        self.values[slot.index] = value;
        true
    }

    /// Updates `key` through a reusable per-key cache, registering it when
    /// absent and latching a non-finite value exactly as
    /// [`Self::set_or_register`] does.
    ///
    /// On a generation match and a finite value the cached dense index makes
    /// the write a bounds-checked store with no key hashing; on a cache miss,
    /// a stale generation, or a non-finite value the write routes through
    /// the keyed path and the cache is refreshed.
    #[inline]
    pub fn set_cached(&mut self, cache: &mut TelemetrySlotCache, key: &str, value: f64) {
        if cache.schema_id != self.schema.id {
            cache.schema_id = self.schema.id;
            cache.slot = self.schema.slot(key);
        }
        if let Some(index) = cache.slot {
            let slot = TelemetrySlot {
                schema_id: cache.schema_id,
                index,
            };
            if self.set_slot(slot, value) {
                return;
            }
        }
        self.set_or_register(key, value);
        cache.schema_id = self.schema.id;
        cache.slot = self.schema.slot(key);
    }

    /// Updates `key` through a reusable per-key cache with [`Self::set`]'s
    /// exact fallback semantics: the key must already be registered, and a
    /// cached miss latches the unknown key without registering it.
    ///
    /// On a generation match and a finite value the cached dense index makes
    /// the write a bounds-checked store with no key hashing; a stale
    /// generation re-resolves the key against the current schema, and a
    /// cached miss or a non-finite value routes through [`Self::set`] (never
    /// [`Self::set_or_register`]), so `unknown_key_latch`, `non_finite_latch`,
    /// sealed-map rejection and `unregister` invalidation behave exactly as a
    /// keyed `set` does. Unlike [`Self::set_cached`], an absent key is never
    /// registered: a producer that owns a fixed channel set and must not grow
    /// the schema uses this instead.
    #[inline]
    pub fn set_existing_cached(&mut self, cache: &mut TelemetrySlotCache, key: &str, value: f64) {
        if cache.schema_id != self.schema.id {
            cache.schema_id = self.schema.id;
            cache.slot = self.schema.slot(key);
        }
        if let Some(index) = cache.slot {
            let slot = TelemetrySlot {
                schema_id: cache.schema_id,
                index,
            };
            if self.set_slot(slot, value) {
                return;
            }
        }
        // A cached miss, a stale slot, or a non-finite value: the keyed path
        // latches and logs exactly as `set` always did, and never registers.
        self.set(key, value);
    }

    /// Writes `value` through a cache without a key, returning `true` when
    /// the fast path applied.
    ///
    /// Returns `false` when the cache is stale, cached a miss, or `value` is
    /// non-finite, so the caller can format the real key and route through
    /// [`Self::set_cached`] or [`Self::set`]. This is the steady-state
    /// finite-hit path that skips key formatting and hashing entirely.
    #[inline]
    #[must_use]
    pub fn try_set_cached(&mut self, cache: &TelemetrySlotCache, value: f64) -> bool {
        if cache.schema_id != self.schema.id || !value.is_finite() {
            return false;
        }
        let Some(index) = cache.slot else {
            return false;
        };
        let Some(slot) = self.values.get_mut(index) else {
            return false;
        };
        *slot = value;
        true
    }

    /// Withdraws a channel's value for the current step: `get` reports
    /// `None` until the next write. The key stays registered: the slot
    /// holds a NaN payload only `remove` can store (every write rejects
    /// non-finite values and stores nothing it rejects), so the next `set`
    /// takes the value back without latching, and the map's key set never
    /// changes (the snapshot's in-place copy keeps its fast path). This is
    /// how a producer publishes the absence of a quantity it owns (an
    /// actor key it did not emit this step): the output cell reads null,
    /// never a substituted sentinel. A key never registered is logged and
    /// ignored.
    pub fn remove(&mut self, key: &str) {
        if let Some(index) = self.schema.slot(key) {
            self.values[index] = f64::NAN;
        } else {
            tracing::debug!(key = %key, "Telemetry::remove of an unregistered key");
        }
    }

    /// Withdraws a channel's registration: the key leaves the map, so
    /// `get` reports `None` and the key set no longer contains it. This is
    /// the restore path's write for a channel whose registration is itself
    /// state (a lazily registered channel whose saved map omitted the key):
    /// a checkpoint replaces the whole telemetry timeline, so the restored
    /// map is the saved map's key set, never the union with the pre-restore
    /// run's. A key not registered is a no-op.
    ///
    /// Intended for lazily registered channels on a map built without
    /// declarations. On a sealed map the declaration set is untouched: a
    /// withdrawn declared key's `set` latches as unknown (the slot is
    /// gone) until an `insert` or `set_or_register` re-registers it, which
    /// the surviving declaration admits without an undeclared-key latch.
    ///
    /// A successful withdrawal is structural: the schema takes a fresh
    /// generation, so a stale slot or cache is invalidated.
    pub fn unregister(&mut self, key: &str) {
        let Some(index) = self.schema.slot(key) else {
            return;
        };
        self.values.swap_remove(index);
        let schema = Arc::make_mut(&mut self.schema);
        schema.keys.swap_remove(index);
        schema.rebuild_index();
        schema.id = next_schema_id();
    }

    #[inline]
    #[must_use]
    pub fn get(&self, key: &str) -> Option<f64> {
        match self.raw_get(key) {
            // The withdrawn marker: the channel's value is absent this
            // step.
            Some(value) if value.is_nan() => None,
            Some(value) => {
                #[cfg(debug_assertions)]
                assert!(
                    value.is_finite(),
                    "Telemetry::get found non-finite value {value} for key '{key}'"
                );
                Some(value)
            }
            None => None,
        }
    }

    /// Whether `key` is registered (a withdrawn NaN marker still counts as
    /// registered).
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.schema.slot(key).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.schema.keys.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.schema.keys.is_empty()
    }

    /// The first non-finite write this map saw, as `(key, value)`.
    ///
    /// The dwelling fails the step with `HaresError::NanDetected` naming the
    /// owner and the key. The first bad write is the diagnosis: later
    /// rejections never overwrite an existing latch, and the latched value is
    /// deliberately not stored in the map. `clear()` resets the latch: a
    /// cleared map is a clean map.
    #[must_use]
    pub fn non_finite_latch(&self) -> Option<&(String, f64)> {
        self.non_finite_latch.as_ref()
    }

    /// The first unknown key a `set` call saw, if any.
    ///
    /// The dwelling fails the step naming the equipment and the key. The
    /// first bad write is the diagnosis: later rejections never overwrite an
    /// existing latch. `clear()` resets the latch: a cleared map is a clean
    /// map.
    #[must_use]
    pub fn unknown_key_latch(&self) -> Option<&str> {
        self.unknown_key_latch.as_deref()
    }

    /// Removes every channel and clears both latches and the seal. A
    /// non-empty map takes a fresh schema generation (a cache or slot from
    /// before the clear is invalidated); an already-empty map keeps its
    /// schema generation while still clearing both latches and the seal.
    pub fn clear(&mut self) {
        self.non_finite_latch = None;
        self.unknown_key_latch = None;
        self.sealed = None;
        if self.schema.keys.is_empty() {
            return;
        }
        self.values.clear();
        self.schema = Arc::new(TelemetrySchema {
            id: next_schema_id(),
            keys: Vec::new(),
            index: HashTable::new(),
        });
    }

    /// The registered key names, in registration order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.schema.keys.iter().map(Cow::as_ref)
    }

    /// Every registered channel with a finite value, in registration order.
    /// A withdrawn channel (the NaN marker) is skipped.
    pub fn iter(&self) -> impl Iterator<Item = (&str, f64)> {
        self.iter_all().filter(|(_, value)| !value.is_nan())
    }

    /// Every registered channel including a withdrawn NaN marker, in
    /// registration order. This is the serde serialisation face: binary
    /// codecs preserve withdrawn NaN slots, while JSON checkpoints require
    /// every channel to be finite and unlatched (deserialisation does not
    /// preserve registration order).
    pub fn iter_all(&self) -> TelemetryIter<'_> {
        TelemetryIter {
            keys: &self.schema.keys,
            values: &self.values,
            front: 0,
            back: self.schema.keys.len(),
        }
    }
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Borrowed iteration over every registered channel, including withdrawn
/// NaN markers.
pub struct TelemetryIter<'a> {
    keys: &'a [Cow<'static, str>],
    values: &'a [f64],
    front: usize,
    back: usize,
}

impl<'a> Iterator for TelemetryIter<'a> {
    type Item = (&'a str, f64);

    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        let index = self.front;
        self.front += 1;
        Some((self.keys[index].as_ref(), self.values[index]))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.back - self.front;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for TelemetryIter<'_> {}

impl DoubleEndedIterator for TelemetryIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        self.back -= 1;
        Some((self.keys[self.back].as_ref(), self.values[self.back]))
    }
}

impl Clone for Telemetry {
    fn clone(&self) -> Self {
        Self {
            schema: Arc::clone(&self.schema),
            values: self.values.clone(),
            non_finite_latch: self.non_finite_latch.clone(),
            unknown_key_latch: self.unknown_key_latch.clone(),
            sealed: self.sealed.clone(),
        }
    }

    /// Copies `source` over `self` in place. When both maps share the same
    /// schema `Arc` (the steady state: the snapshot and the producer agree on
    /// the key set) only the `f64` values are overwritten and nothing
    /// allocates. Otherwise the destination adopts the source's schema and
    /// reuses its value capacity. The latches copy through `Option::clone_from`
    /// in both cases, which allocates nothing when both sides agree (the
    /// steady state): a latched source always yields a latched copy, and a
    /// clean source clears a latched destination's latches.
    fn clone_from(&mut self, source: &Self) {
        if Arc::ptr_eq(&self.schema, &source.schema) {
            self.values.copy_from_slice(&source.values);
        } else {
            self.schema = Arc::clone(&source.schema);
            self.values.clear();
            self.values.extend_from_slice(&source.values);
        }
        self.non_finite_latch.clone_from(&source.non_finite_latch);
        self.unknown_key_latch.clone_from(&source.unknown_key_latch);
        self.sealed.clone_from(&source.sealed);
    }
}

/// The latched `(key, value)` pair's equality: the latched value may be
/// the non-finite write itself, and NaN is not `==` NaN, so the pair
/// compares by the key and by both-values-NaN or exact equality.
fn latch_eq(a: &Option<(String, f64)>, b: &Option<(String, f64)>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some((key_a, value_a)), Some((key_b, value_b))) => {
            key_a == key_b && (value_a == value_b || (value_a.is_nan() && value_b.is_nan()))
        }
        _ => false,
    }
}

/// Equality reads through the withdrawn marker: two maps agree when their
/// key sets agree and every channel's value agrees, a withdrawn channel
/// (the NaN payload) equal to another withdrawn one. A shared schema takes
/// the slice compare; distinct schemas compare order-independently by key,
/// so a checkpoint's arbitrary key order still equals the live map.
impl PartialEq for Telemetry {
    fn eq(&self, other: &Self) -> bool {
        let values_eq = if Arc::ptr_eq(&self.schema, &other.schema) {
            self.values
                .iter()
                .zip(&other.values)
                .all(|(a, b)| a == b || (a.is_nan() && b.is_nan()))
        } else {
            self.schema.keys.len() == other.schema.keys.len()
                && self.schema.keys.iter().enumerate().all(|(index, key)| {
                    other.schema.slot(key).is_some_and(|other_index| {
                        let a = self.values[index];
                        let b = other.values[other_index];
                        a == b || (a.is_nan() && b.is_nan())
                    })
                })
        };
        values_eq
            && latch_eq(&self.non_finite_latch, &other.non_finite_latch)
            && self.unknown_key_latch == other.unknown_key_latch
            && self.sealed == other.sealed
    }
}

/// `Debug` omits the schema generation and the hash-table buckets and sorts
/// the registered channels and the sealed key set, so two maps with equal
/// content print identically regardless of construction order.
impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries: std::collections::BTreeMap<&str, f64> = self
            .schema
            .keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.as_ref(), self.values[index]))
            .collect();
        let sealed = self.sealed.as_ref().map(|keys| {
            let mut sorted: Vec<&String> = keys.iter().collect();
            sorted.sort();
            sorted
        });
        f.debug_tuple("Telemetry")
            .field(&entries)
            .field(&self.non_finite_latch)
            .field(&self.unknown_key_latch)
            .field(&sealed)
            .finish()
    }
}

/// The serialisation face of a [`Telemetry`]: a map of every registered
/// channel, including withdrawn NaN markers, without materialising a
/// temporary `HashMap`.
struct TelemetryEntries<'a>(&'a Telemetry);

impl Serialize for TelemetryEntries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0.iter_all() {
            map.serialize_entry(key, &value)?;
        }
        map.end()
    }
}

impl Serialize for Telemetry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut tuple = serializer.serialize_tuple_struct("Telemetry", 2)?;
        tuple.serialize_field(&TelemetryEntries(self))?;
        tuple.serialize_field(&self.non_finite_latch)?;
        tuple.end()
    }
}

impl<'de> Deserialize<'de> for Telemetry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TelemetryVisitor;

        impl<'de> Visitor<'de> for TelemetryVisitor {
            type Value = Telemetry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Telemetry tuple of a channel map and a non-finite latch")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Telemetry, A::Error> {
                let channels: std::collections::HashMap<String, f64> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let latch: Option<(String, f64)> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                Ok(Telemetry::from_pairs(channels, latch))
            }
        }

        deserializer.deserialize_tuple_struct("Telemetry", 2, TelemetryVisitor)
    }
}

impl Telemetry {
    /// Builds a map from channel pairs (whose key order is arbitrary and
    /// whose values may include the withdrawn NaN marker) and the serialised
    /// non-finite latch. Duplicate names keep the last value, matching the
    /// `HashMap` collector's established `FromIterator` behaviour.
    fn from_pairs(
        channels: impl IntoIterator<Item = (String, f64)>,
        latch: Option<(String, f64)>,
    ) -> Self {
        let channels = channels.into_iter();
        let mut schema = TelemetrySchema::with_capacity(channels.size_hint().0);
        let mut values = Vec::with_capacity(channels.size_hint().0);
        for (key, value) in channels {
            if let Some(index) = schema.slot(&key) {
                values[index] = value;
            } else {
                schema.insert_key(Cow::Owned(key));
                values.push(value);
            }
        }
        Self {
            schema: Arc::new(schema),
            values,
            non_finite_latch: latch,
            unknown_key_latch: None,
            sealed: None,
        }
    }
}

impl<'a> IntoIterator for &'a Telemetry {
    type Item = (&'a str, f64);
    type IntoIter = TelemetryIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_all()
    }
}

impl FromIterator<(String, f64)> for Telemetry {
    fn from_iter<T: IntoIterator<Item = (String, f64)>>(iter: T) -> Self {
        Self::from_pairs(iter, None)
    }
}

#[cfg(test)]
mod tests {
    use super::{Telemetry, TelemetrySlot, TelemetrySlotCache};
    use crate::output::TelemetryField;

    #[test]
    fn clone_impl_covers_every_field() {
        // Destructuring pins the field count: adding a field fails to
        // compile here, so the hand-written `Clone` cannot silently miss
        // it.
        let telemetry = Telemetry::new();
        let Telemetry {
            schema: _,
            values: _,
            non_finite_latch: _,
            unknown_key_latch: _,
            sealed: _,
        } = telemetry;
    }

    #[test]
    fn telemetry_from_iter_and_accessors_work() {
        let telemetry = Telemetry::from_iter(vec![
            ("power_kw".to_string(), 3.2),
            ("soc".to_string(), 0.8),
        ]);
        assert_eq!(telemetry.get("power_kw"), Some(3.2));
        assert_eq!(telemetry.get("soc"), Some(0.8));
        assert_eq!(telemetry.len(), 2);
    }

    #[test]
    fn telemetry_from_iter_keeps_the_last_value_for_duplicate_keys() {
        let telemetry = Telemetry::from_iter(vec![
            ("power_kw".to_string(), 1.0),
            ("soc".to_string(), 0.5),
            ("power_kw".to_string(), 3.2),
        ]);

        assert_eq!(telemetry.len(), 2);
        assert_eq!(telemetry.get("power_kw"), Some(3.2));
        assert_eq!(telemetry.iter_all().count(), 2);
    }

    #[test]
    fn set_updates_registered_key() {
        let mut t = Telemetry::new();
        t.insert("v", 1.0);
        t.set("v", 42.0);
        assert_eq!(t.get("v"), Some(42.0));
    }

    #[test]
    fn unregister_drops_the_key_and_its_slot() {
        // A lazily registered channel's registration is its timeline: the
        // restore path removes the key when the saved map omitted it, so
        // the key set (not only `get`) must lose it.
        let mut t = Telemetry::new();
        t.insert("kept", 1.0);
        t.insert("lazy", 2.0);
        t.unregister("lazy");
        assert_eq!(t.get("lazy"), None);
        assert!(!t.contains_key("lazy"));
        assert_eq!(t.len(), 1);
        assert_eq!(t.get("kept"), Some(1.0));
        // An absent key is a no-op, not a latch: unregistering a channel
        // the map never held is the "still never registered" state.
        t.unregister("never");
        assert_eq!(t.len(), 1);
        assert_eq!(t.unknown_key_latch(), None);
    }

    #[test]
    fn unregister_on_a_sealed_map_keeps_the_declaration() {
        // The declaration set is unregister's untouched field: the
        // withdrawn declared key's slot is gone (a plain `set` of it
        // latches as unknown), while `insert` and `set_or_register`
        // re-register it because the declaration still holds the name.
        let fields = vec![TelemetryField::power_kw("charge_kw", "charging power")];
        let mut t = Telemetry::from_fields(&fields);
        t.set("charge_kw", 1.0);
        t.unregister("charge_kw");
        assert_eq!(t.get("charge_kw"), None);
        assert!(
            t.sealed_keys()
                .is_some_and(|keys| keys.contains("charge_kw")),
            "the declaration survives the removal"
        );
        // A registering write is admitted by the surviving declaration: no
        // undeclared-key latch fires.
        t.insert("charge_kw", 2.0);
        assert_eq!(t.get("charge_kw"), Some(2.0));
        assert_eq!(t.unknown_key_latch(), None);
        // The plain `set` of a withdrawn declared key latches as unknown:
        // the slot is gone until a registering write restores it.
        t.unregister("charge_kw");
        t.set("charge_kw", 3.0);
        assert_eq!(t.get("charge_kw"), None);
        assert_eq!(t.unknown_key_latch(), Some("charge_kw"));
    }

    #[test]
    fn set_unknown_key_is_latched() {
        let mut t = Telemetry::new();
        t.set("nonexistent", 1.0);
        assert_eq!(
            t.get("nonexistent"),
            None,
            "a set on an unregistered key must not add the key"
        );
        assert_eq!(
            t.unknown_key_latch(),
            Some("nonexistent"),
            "a set on an unregistered key must latch"
        );
    }

    #[test]
    fn unknown_key_latch_keeps_the_first_rejection() {
        let mut t = Telemetry::new();
        t.set("first", 1.0);
        t.set("second", 1.0);
        assert_eq!(
            t.unknown_key_latch(),
            Some("first"),
            "the first bad write is the diagnosis; later rejections must not \
             overwrite the latch"
        );
    }

    #[test]
    fn telemetry_insert_rejects_nan_and_latches() {
        let mut t = Telemetry::new();
        let prev = t.insert("test", f64::NAN);
        assert!(prev.is_none(), "insert of NaN must not modify the map");
        assert!(t.get("test").is_none(), "NaN must not enter the map");
        let latch = t
            .non_finite_latch()
            .expect("the first non-finite write must be latched");
        assert_eq!(latch.0, "test");
        assert!(latch.1.is_nan());
    }

    #[test]
    fn telemetry_insert_rejects_pos_infinity_and_latches() {
        let mut t = Telemetry::new();
        let result = t.insert("test", f64::INFINITY);
        assert!(
            result.is_none(),
            "insert of +Infinity must not modify the map"
        );
        assert_eq!(
            t.non_finite_latch(),
            Some(&("test".to_string(), f64::INFINITY))
        );
    }

    #[test]
    fn telemetry_insert_rejects_neg_infinity_and_latches() {
        let mut t = Telemetry::new();
        let result = t.insert("test", f64::NEG_INFINITY);
        assert!(
            result.is_none(),
            "insert of -Infinity must not modify the map"
        );
        assert_eq!(
            t.non_finite_latch(),
            Some(&("test".to_string(), f64::NEG_INFINITY))
        );
    }

    #[test]
    fn telemetry_insert_accepts_finite() {
        let mut t = Telemetry::new();
        let prev = t.insert("test", 42.0);
        assert!(prev.is_none());
        assert_eq!(t.get("test"), Some(42.0));
    }

    #[test]
    fn telemetry_insert_returns_the_previous_raw_value() {
        // The registration path reads the previous value to decide whether a
        // channel was already present; a withdrawn NaN slot must report the
        // NaN, not `None`, so the caller can tell it apart from a miss.
        let mut t = Telemetry::new();
        t.insert("v", 1.0);
        t.remove("v");
        let previous = t.insert("v", 2.0).expect("v is registered");
        assert!(
            previous.is_nan(),
            "insert must return the withdrawn NaN marker, not None"
        );
        assert_eq!(t.get("v"), Some(2.0));
    }

    #[test]
    fn telemetry_set_rejects_non_finite_and_latches() {
        let mut t = Telemetry::new();
        t.insert("v", 1.0);
        t.set("v", f64::NAN);
        assert_eq!(
            t.get("v"),
            Some(1.0),
            "set of NaN must not modify existing value"
        );
        let latch = t.non_finite_latch().expect("a rejected set must latch");
        assert_eq!(latch.0, "v");
        assert!(latch.1.is_nan());
    }

    #[test]
    fn telemetry_latch_keeps_the_first_rejection() {
        let mut t = Telemetry::new();
        let _ = t.insert("first", f64::NAN);
        let _ = t.insert("second", f64::INFINITY);
        t.set("third", f64::NEG_INFINITY);
        let latch = t.non_finite_latch().expect("a rejected write must latch");
        assert_eq!(
            latch.0, "first",
            "the first bad write is the diagnosis; later rejections must not \
             overwrite the latch"
        );
        assert!(latch.1.is_nan());
    }

    #[test]
    fn telemetry_latch_value_is_not_stored_in_the_map() {
        let mut t = Telemetry::new();
        let _ = t.insert("k", f64::NAN);
        assert!(t.get("k").is_none());
        assert_eq!(t.len(), 0, "a rejected write must not add the key");
        assert_eq!(t.iter().count(), 0);
    }

    #[test]
    fn telemetry_clear_clears_the_latch() {
        let mut t = Telemetry::new();
        let _ = t.insert("k", f64::NAN);
        t.clear();
        assert!(
            t.non_finite_latch().is_none(),
            "a cleared map is a clean map"
        );
    }

    #[test]
    fn telemetry_latch_participates_in_clone_and_equality() {
        let mut latched = Telemetry::new();
        let _ = latched.insert("k", f64::INFINITY);
        let clean = Telemetry::new();
        assert_ne!(
            latched, clean,
            "a latched map differs from a clean one; the dwelling treats a \
             latched map as a run failure"
        );
        assert_eq!(latched.clone(), latched);
    }

    #[test]
    fn telemetry_json_round_trip_preserves_a_clean_map() {
        let t = Telemetry::from_iter(vec![("power".to_string(), 3.2)]);
        let json = serde_json::to_string(&t).expect("serialize telemetry");
        let decoded: Telemetry = serde_json::from_str(&json).expect("deserialize telemetry");
        assert_eq!(decoded, t);
        assert!(decoded.non_finite_latch().is_none());
    }

    #[test]
    fn telemetry_json_round_trip_is_finite_value_parity() {
        // JSON has no Infinity or NaN, so a withdrawn channel serialises as
        // `null` and a non-finite latch's value as `null`; the round-trip
        // contract is the finite-value map (see the serialised-shape test
        // for the withdrawn and latched representation).
        let mut t = Telemetry::new();
        t.insert("kept", 1.5);
        t.insert("also", -2.25);
        let json = serde_json::to_string(&t).expect("serialize telemetry");
        let decoded: Telemetry = serde_json::from_str(&json).expect("deserialize telemetry");
        assert_eq!(decoded, t);
        assert_eq!(decoded.get("kept"), Some(1.5));
        assert_eq!(decoded.get("also"), Some(-2.25));
    }

    #[test]
    fn telemetry_serialized_shape_is_a_two_element_tuple() {
        // The tuple-struct shape is the checkpoint wire contract: a
        // `[map, latch]` pair, matching the serde-reflection schema pin.
        let mut t = Telemetry::new();
        let _ = t.insert("power", 3.2);
        t.set("power", f64::INFINITY);
        let value = serde_json::to_value(&t).expect("serialize latched telemetry");
        assert!(
            matches!(
                value,
                serde_json::Value::Array(ref items)
                    if items.len() == 2
                        && items[0].get("power") == Some(&serde_json::json!(3.2))
                        && items[1].get(0) == Some(&serde_json::Value::String("power".to_string()))
                        && items[1].get(1) == Some(&serde_json::Value::Null)
            ),
            "serialized telemetry must be [map, latch], got {value}"
        );
    }

    #[test]
    fn telemetry_get_returns_finite() {
        let mut t = Telemetry::new();
        t.insert("power", 3.2);
        t.insert("soc", 0.8);
        assert_eq!(t.get("power"), Some(3.2));
        assert_eq!(t.get("soc"), Some(0.8));
        assert!(t.get("nonexistent").is_none());
    }

    #[test]
    fn from_fields_registers_exactly_the_declared_keys_and_seals() {
        let fields = vec![
            TelemetryField::power_kw("charge_kw", "charging power"),
            TelemetryField::ratio("soc", "state of charge"),
        ];
        let mut t = Telemetry::from_fields(&fields);
        assert!(t.is_sealed());
        assert_eq!(t.len(), 2);
        assert!(t.get("charge_kw").is_some());
        assert!(t.get("soc").is_some());
        // A set of a declared key works.
        t.set("charge_kw", 4.2);
        assert_eq!(t.get("charge_kw"), Some(4.2));
        // An insert of a new key on a sealed map latches like an unknown set.
        t.insert("undeclared", 1.0);
        assert_eq!(t.unknown_key_latch(), Some("undeclared"));
        assert!(t.get("undeclared").is_none());
    }

    #[test]
    fn schema_id_bumps_on_every_structural_mutation() {
        // A new key is structural even when the schema is uniquely owned.
        let mut t = Telemetry::new();
        t.insert("a", 1.0);
        let after_first = t.schema().id();
        t.insert("b", 2.0);
        let after_second = t.schema().id();
        assert_ne!(
            after_first, after_second,
            "a new key must take a fresh schema generation"
        );

        // Updating an existing key is not structural.
        t.set("a", 10.0);
        t.insert("a", 11.0);
        assert_eq!(
            t.schema().id(),
            after_second,
            "updating an existing key must not change the schema generation"
        );

        // A successful unregister is structural.
        t.unregister("a");
        let after_unregister = t.schema().id();
        assert_ne!(after_unregister, after_second);

        // An absent unregister is not.
        t.unregister("never");
        assert_eq!(t.schema().id(), after_unregister);

        // `remove` is not structural (the slot survives).
        t.remove("b");
        assert_eq!(t.schema().id(), after_unregister);

        // Clearing a non-empty map is structural.
        t.clear();
        let after_clear = t.schema().id();
        assert_ne!(after_clear, after_unregister);

        // Clearing an already-empty map is not.
        t.clear();
        assert_eq!(t.schema().id(), after_clear);
    }

    #[test]
    fn a_uniquely_owned_schema_still_takes_a_fresh_generation() {
        // `with_capacity` mints a schema no other map shares, so the
        // structural insert mutates it in place; the generation must still
        // bump, or a slot minted before the insert would alias a different
        // key on the mutated map.
        let mut unique = Telemetry::with_capacity(2);
        let before = unique.schema().id();
        unique.insert("a", 1.0);
        assert_ne!(unique.schema().id(), before);
        let after_insert = unique.schema().id();
        unique.unregister("a");
        assert_ne!(unique.schema().id(), after_insert);
    }

    #[test]
    fn forked_clone_slot_never_addresses_a_different_key() {
        // A slot minted before a fork must be rejected on the mutated fork,
        // not silently write whichever key shifted into its index.
        let mut original = Telemetry::new();
        original.insert("first", 1.0);
        original.insert("second", 2.0);
        let slot = original.slot("second").expect("second is registered");
        let mut cache = TelemetrySlotCache::default();
        assert_eq!(cache.get(&original, "second"), Some(2.0));

        let mut fork = original.clone();
        fork.unregister("first");

        assert!(
            !fork.set_slot(slot, 99.0),
            "a slot from a structurally mutated fork's ancestor must be rejected"
        );
        assert!(
            !fork.try_set_cached(&cache, 99.0),
            "a cache from the fork's ancestor must not write through its old slot"
        );
        assert_eq!(
            cache.get(&fork, "second"),
            Some(2.0),
            "the cache must refresh to the shifted slot on the fork"
        );
        assert_eq!(fork.get("second"), Some(2.0));
        assert_eq!(fork.get("first"), None);
        // The original still accepts its own slot.
        assert!(original.set_slot(slot, 99.0));
        assert_eq!(original.get("second"), Some(99.0));
    }

    #[test]
    fn slot_cache_reads_hits_misses_and_refreshes_after_schema_change() {
        // One cache per key: the schema generation alone cannot tell two
        // keys apart, so a cache is bound to the key it was resolved for.
        let mut telemetry = Telemetry::new();
        telemetry.insert("power", 1.0);
        let mut power_cache = TelemetrySlotCache::default();

        assert_eq!(power_cache.get(&telemetry, "power"), Some(1.0));
        telemetry.set("power", 2.0);
        assert_eq!(
            power_cache.get(&telemetry, "power"),
            Some(2.0),
            "a cached hit must read the current value"
        );

        // A cached miss stays a miss in O(1) until the schema changes.
        let mut absent_cache = TelemetrySlotCache::default();
        assert_eq!(absent_cache.get(&telemetry, "absent"), None);
        assert_eq!(absent_cache.get(&telemetry, "absent"), None);

        // Lazy registration changes the generation and refreshes a cached
        // miss into a hit, as happens when SHR first appears.
        telemetry.set_or_register("absent", 5.0);
        assert_eq!(absent_cache.get(&telemetry, "absent"), Some(5.0));

        // A withdrawn channel reads None through the cache.
        telemetry.remove("power");
        assert_eq!(power_cache.get(&telemetry, "power"), None);

        // `unregister` invalidates the refreshed cached slot.
        telemetry.unregister("absent");
        assert_eq!(absent_cache.get(&telemetry, "absent"), None);
    }

    #[test]
    fn set_cached_registers_lazily_and_latches_non_finite() {
        let mut telemetry = Telemetry::new();
        let mut cache = TelemetrySlotCache::default();

        // A finite write to an absent key registers it.
        telemetry.set_cached(&mut cache, "lazy", 3.0);
        assert_eq!(telemetry.get("lazy"), Some(3.0));

        // The cached slot then updates in place.
        telemetry.set_cached(&mut cache, "lazy", 4.0);
        assert_eq!(telemetry.get("lazy"), Some(4.0));

        // A non-finite write latches and leaves the value untouched.
        telemetry.set_cached(&mut cache, "lazy", f64::NAN);
        assert_eq!(telemetry.get("lazy"), Some(4.0));
        assert_eq!(
            telemetry.non_finite_latch().map(|(key, _)| key.as_str()),
            Some("lazy")
        );

        // A non-finite write of an absent key does not register it.
        telemetry.set_cached(&mut cache, "never", f64::INFINITY);
        assert!(!telemetry.contains_key("never"));
    }

    #[test]
    fn set_cached_rejects_an_undeclared_key_on_a_sealed_map() {
        let fields = vec![TelemetryField::power_kw("declared", "declared")];
        let mut telemetry = Telemetry::from_fields(&fields);
        let mut cache = TelemetrySlotCache::default();

        telemetry.set_cached(&mut cache, "undeclared", 1.0);
        assert!(!telemetry.contains_key("undeclared"));
        assert_eq!(telemetry.unknown_key_latch(), Some("undeclared"));

        // The declared key still takes its cached fast path.
        telemetry.set_cached(&mut cache, "declared", 2.0);
        assert_eq!(telemetry.get("declared"), Some(2.0));
    }

    #[test]
    fn set_existing_cached_writes_registered_keys_and_refreshes_stale_generations() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("power", 1.0);
        let mut cache = TelemetrySlotCache::default();

        // The first write resolves the cache; the second takes the cached slot.
        telemetry.set_existing_cached(&mut cache, "power", 2.0);
        assert_eq!(telemetry.get("power"), Some(2.0));
        telemetry.set_existing_cached(&mut cache, "power", 3.0);
        assert_eq!(telemetry.get("power"), Some(3.0));

        // A structural insert invalidates the generation: the write refreshes
        // and lands on the same key, never a shifted one.
        telemetry.insert("other", 0.0);
        telemetry.set_existing_cached(&mut cache, "power", 4.0);
        assert_eq!(telemetry.get("power"), Some(4.0));
        assert_eq!(telemetry.get("other"), Some(0.0));

        // A successful unregister is structural too: the already-resolved
        // cache must refresh, then latch the withdrawn key as unknown rather
        // than writing the tail key that shifted into its old slot.
        telemetry.insert("tail", 6.0);
        let mut other_cache = TelemetrySlotCache::default();
        telemetry.set_existing_cached(&mut other_cache, "other", 1.0);
        telemetry.unregister("other");
        telemetry.set_existing_cached(&mut other_cache, "other", 5.0);
        assert_eq!(telemetry.get("other"), None);
        assert!(!telemetry.contains_key("other"));
        assert_eq!(telemetry.get("tail"), Some(6.0));
        assert_eq!(telemetry.unknown_key_latch(), Some("other"));
    }

    #[test]
    fn set_existing_cached_latches_unknown_keys_without_registering() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("declared", 1.0);
        let mut cache = TelemetrySlotCache::default();

        telemetry.set_existing_cached(&mut cache, "absent", 9.0);
        assert!(!telemetry.contains_key("absent"));
        assert_eq!(telemetry.get("absent"), None);
        assert_eq!(telemetry.unknown_key_latch(), Some("absent"));

        // The same on a sealed declaration map: an undeclared key latches and
        // is never registered, while a declared key keeps its cached path.
        let fields = vec![TelemetryField::power_kw("declared", "declared")];
        let mut sealed = Telemetry::from_fields(&fields);
        let mut sealed_cache = TelemetrySlotCache::default();
        sealed.set_existing_cached(&mut sealed_cache, "undeclared", 9.0);
        assert!(!sealed.contains_key("undeclared"));
        assert_eq!(sealed.unknown_key_latch(), Some("undeclared"));
        let mut declared_cache = TelemetrySlotCache::default();
        sealed.set_existing_cached(&mut declared_cache, "declared", 2.0);
        assert_eq!(sealed.get("declared"), Some(2.0));
    }

    #[test]
    fn set_existing_cached_latches_non_finite_without_overwriting() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut telemetry = Telemetry::new();
            telemetry.insert("power", 1.0);
            let mut cache = TelemetrySlotCache::default();
            telemetry.set_existing_cached(&mut cache, "power", 2.0);

            telemetry.set_existing_cached(&mut cache, "power", bad);
            assert_eq!(
                telemetry.get("power"),
                Some(2.0),
                "a rejected non-finite write must leave the stored value untouched"
            );
            let latch = telemetry
                .non_finite_latch()
                .expect("each rejected non-finite write must latch independently");
            assert_eq!(latch.0, "power");
            assert_eq!(latch.1.to_bits(), bad.to_bits());
        }
    }

    #[test]
    fn set_existing_cached_repopulates_a_withdrawn_slot() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("power", 1.0);
        let mut cache = TelemetrySlotCache::default();
        telemetry.set_existing_cached(&mut cache, "power", 2.0);

        telemetry.remove("power");
        assert_eq!(telemetry.get("power"), None);

        // `remove` is not structural: the cached slot still points at the key,
        // so the next write takes the value back without latching.
        telemetry.set_existing_cached(&mut cache, "power", 7.0);
        assert_eq!(telemetry.get("power"), Some(7.0));
        assert_eq!(telemetry.unknown_key_latch(), None);
        assert_eq!(telemetry.non_finite_latch(), None);
    }

    #[test]
    fn try_set_cached_only_takes_the_finite_hit_fast_path() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("power", 1.0);
        let mut cache = TelemetrySlotCache::default();

        assert!(
            !telemetry.try_set_cached(&cache, 2.0),
            "an uninitialised cache must miss"
        );
        // Prime the cache with a lookup.
        assert_eq!(cache.get(&telemetry, "power"), Some(1.0));
        assert!(telemetry.try_set_cached(&cache, 3.0));
        assert_eq!(telemetry.get("power"), Some(3.0));

        // Non-finite is not the fast path.
        assert!(!telemetry.try_set_cached(&cache, f64::NAN));
        assert_eq!(telemetry.get("power"), Some(3.0));

        // A cached miss stays a miss.
        let mut absent_cache = TelemetrySlotCache::default();
        assert_eq!(absent_cache.get(&telemetry, "absent"), None);
        assert!(!telemetry.try_set_cached(&absent_cache, 4.0));

        // A schema change invalidates the cache.
        telemetry.insert("other", 9.0);
        assert!(
            !telemetry.try_set_cached(&cache, 5.0),
            "a stale generation must fall back"
        );
    }

    #[test]
    fn set_slot_rejects_a_foreign_generation_and_non_finite() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("power", 1.0);
        let slot = telemetry.slot("power").expect("power is registered");

        assert!(!telemetry.set_slot(slot, f64::NAN));
        assert_eq!(telemetry.get("power"), Some(1.0));
        assert!(telemetry.set_slot(slot, 7.0));
        assert_eq!(telemetry.get("power"), Some(7.0));

        // A structurally mutated map rejects the old slot.
        telemetry.insert("other", 0.0);
        assert!(!telemetry.set_slot(slot, 8.0));

        // An out-of-bounds index is rejected, never a panic.
        let foreign = TelemetrySlot {
            schema_id: telemetry.schema().id(),
            index: usize::MAX,
        };
        assert!(!telemetry.set_slot(foreign, 8.0));
    }

    #[test]
    fn partial_eq_is_order_independent_and_nan_aware() {
        let mut left = Telemetry::new();
        left.insert("a", 1.0);
        left.insert("b", 2.0);

        // A distinct schema with the same content in another order.
        let mut right = Telemetry::new();
        right.insert("b", 2.0);
        right.insert("a", 1.0);
        assert_eq!(left, right);
        assert!(!std::sync::Arc::ptr_eq(&left.schema, &right.schema));

        // A shared schema takes the fast slice compare.
        let shared = left.clone();
        assert_eq!(left, shared);

        // Paired withdrawn channels compare equal.
        let mut withdrawn_left = left.clone();
        withdrawn_left.remove("a");
        let mut withdrawn_right = right.clone();
        withdrawn_right.remove("a");
        assert_eq!(withdrawn_left, withdrawn_right);

        // A withdrawn channel differs from a live one.
        assert_ne!(withdrawn_left, left);

        // Different values differ.
        let mut changed = right.clone();
        changed.set("b", 3.0);
        assert_ne!(changed, right);

        // The latches and the seal participate, independently of values.
        let mut latched = left.clone();
        latched.set("a", f64::NAN);
        assert_ne!(latched, left);
        let mut also_latched = right.clone();
        also_latched.set("a", f64::NAN);
        assert_eq!(latched, also_latched);
        let mut unknown_key = left.clone();
        unknown_key.set("missing", 1.0);
        assert_ne!(unknown_key, left);

        let fields = vec![
            TelemetryField::power_kw("a", "a"),
            TelemetryField::ratio("b", "b"),
        ];
        let mut sealed = Telemetry::from_fields(&fields);
        sealed.set("a", 1.0);
        sealed.set("b", 2.0);
        assert_ne!(
            left, sealed,
            "equal channel contents do not erase the sealed-map distinction"
        );
    }

    #[test]
    fn debug_is_construction_order_independent() {
        let mut left = Telemetry::new();
        left.insert("a", 1.0);
        left.insert("b", 2.0);
        let mut right = Telemetry::new();
        right.insert("b", 2.0);
        right.insert("a", 1.0);
        assert_eq!(format!("{left:?}"), format!("{right:?}"));

        // A different value changes the rendering.
        let mut changed = right.clone();
        changed.set("b", 3.0);
        assert_ne!(format!("{left:?}"), format!("{changed:?}"));

        let mut fields = vec![
            TelemetryField::power_kw("a", "a"),
            TelemetryField::ratio("b", "b"),
        ];
        let sealed_left = Telemetry::from_fields(&fields);
        fields.reverse();
        let sealed_right = Telemetry::from_fields(&fields);
        assert_eq!(
            format!("{sealed_left:?}"),
            format!("{sealed_right:?}"),
            "both registered channels and sealed declarations must be sorted"
        );
    }

    #[test]
    fn iter_skips_withdrawn_but_iter_all_includes_it() {
        let mut t = Telemetry::new();
        t.insert("kept", 1.0);
        t.insert("withdrawn", 2.0);
        t.remove("withdrawn");
        assert_eq!(t.iter().count(), 1);
        assert_eq!(t.iter_all().count(), 2);
        assert_eq!(t.keys().count(), 2);
        assert_eq!((&t).into_iter().count(), 2);
    }

    #[test]
    fn many_keys_collide_and_resolve() {
        // The open-addressed table must keep every key addressable across
        // table growth and collisions.
        let mut t = Telemetry::with_capacity(4);
        let keys: Vec<String> = (0..512).map(|i| format!("channel_{i}")).collect();
        for (i, key) in keys.iter().enumerate() {
            t.insert(key.clone(), i as f64);
        }
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(t.get(key), Some(i as f64));
        }
        for key in &keys {
            t.unregister(key);
        }
        assert!(t.is_empty());
        assert_eq!(t.iter_all().count(), 0);
    }
}
