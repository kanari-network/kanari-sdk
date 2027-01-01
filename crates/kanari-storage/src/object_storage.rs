// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object storage backend with persistent and in-memory implementations.

use crate::persistent_store::{PersistentStore, PersistentStoreError};
use anyhow::Result;
use kanari_types::transaction::{ObjectOwnerKind, object_digest_v1};
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

#[derive(Debug)]
pub enum ObjectStorageError {
    PersistenceError(anyhow::Error),
}

impl std::fmt::Display for ObjectStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PersistenceError(e) => write!(f, "PersistenceError: {e}"),
        }
    }
}

impl std::error::Error for ObjectStorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PersistenceError(e) => e.source(),
        }
    }
}

impl From<anyhow::Error> for ObjectStorageError {
    fn from(e: anyhow::Error) -> Self {
        Self::PersistenceError(e)
    }
}

impl From<PersistentStoreError> for ObjectStorageError {
    fn from(e: PersistentStoreError) -> Self {
        Self::PersistenceError(e.into())
    }
}

/// Trait abstraction for object storage backends.
///
/// Mutation goes through `StateManager` commit paths; this trait intentionally
/// exposes reads/cache maintenance only (no raw store/delete bypass).
pub trait ObjectStore: Send + Sync {
    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError>;
    /// Replaces the cached copy of `obj` after its persistent record was
    /// rewritten out-of-band.
    /// Backends without a local cache can no-op.
    fn refresh_cached_object(&self, _obj: StoredObject) {}
    fn count(&self) -> usize;
    fn clear_cache(&self) -> Result<(), ObjectStorageError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredObject {
    pub id: String,
    pub owner: AccountAddress,
    pub owner_kind: ObjectOwnerKind,
    pub type_name: String,
    pub data: Vec<u8>,
    pub version: u64,
}

impl StoredObject {
    /// Canonical digest over this stored object's full mutable state.
    ///
    /// Must stay byte-identical to [`CreatedObject::digest`] so input
    /// validation, effects and replay all commit to the same value.
    #[must_use]
    pub fn digest(&self) -> String {
        object_digest_v1(&self.id, self.version, &self.owner_kind, &self.type_name, &self.data)
    }

    /// Returns the current address owner recorded by `owner_kind`.
    ///
    /// Object owners are deliberately excluded: only real address accounts may
    /// pass sender/authorization checks. Use [`Self::current_owner_address`]
    /// when maintaining the owner index.
    #[must_use]
    pub fn current_address_owner(&self) -> Option<AccountAddress> {
        self.owner_kind.address_account_strict()
    }

    /// Returns the owning address for address- and object-owned objects. The
    /// `owner` field is the parent object id's address for object owners.
    #[must_use]
    pub fn current_owner_address(&self) -> Option<AccountAddress> {
        self.owner_kind.owner_address()
    }

    /// Keeps the owner field aligned with the canonical ownership tag.
    pub fn normalize_owner(&mut self) {
        if let Some(owner) = self.current_owner_address() {
            self.owner = owner;
        }
    }

    #[cfg(test)]
    pub fn owner_address(&self) -> Option<AccountAddress> {
        self.current_address_owner()
    }
}

struct InnerState {
    objects: BTreeMap<String, StoredObject>,
    /// Bumped on every mutation. `get_object` loads from the store outside
    /// the lock; it only caches the loaded value when this counter is
    /// unchanged, so a concurrent delete/store can never be resurrected.
    generation: u64,
}

pub struct ObjectStorage {
    state: Arc<RwLock<InnerState>>,
    persistent: Option<Arc<PersistentStore>>,
}

impl ObjectStorage {
    fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(InnerState { objects: BTreeMap::new(), generation: 0 })),
            persistent: None,
        }
    }

    /// Returns a boxed in-memory object store with no persistence.
    #[must_use]
    pub fn boxed_inmemory() -> Box<dyn ObjectStore> {
        Box::new(Self::new())
    }
}

impl Default for ObjectStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectStorage {
    /// Creates an `ObjectStorage` backed by the given persistent store,
    /// rebuilding the cache from canonical `object:` records.
    ///
    /// Object records are the single authority: no persisted index is read or
    /// written. Malformed object payloads abort startup (fail-closed) so the
    /// cache never silently diverges from what can be loaded.
    pub fn new_with_store(store: Arc<PersistentStore>) -> Result<Self> {
        // Rebuild selects each live object's latest version through its
        // pointer (versioned layout only; legacy records are not read).
        // Malformed records abort startup (fail-closed) and a dangling
        // pointer is corruption, not a miss.
        let mut pointers: BTreeMap<String, u64> = BTreeMap::new();
        let mut versioned: BTreeMap<String, BTreeMap<u64, StoredObject>> = BTreeMap::new();
        let entries = store.logical_entries_filtered(crate::keys::is_object_key_family)?;
        for (key, bytes) in entries {
            if let Some(raw_id) = key.strip_prefix(crate::keys::OBJECT_LATEST_KEY_PREFIX) {
                let raw_id = std::str::from_utf8(raw_id)
                    .map_err(|_| anyhow::anyhow!("object latest pointer key is not valid UTF-8"))?;
                let id = crate::ids::canonical_object_id(raw_id).ok_or_else(|| {
                    anyhow::anyhow!("object latest pointer has an invalid key: {raw_id}")
                })?;
                let version: u64 = bcs::from_bytes(&bytes).map_err(|e| {
                    anyhow::anyhow!("failed to decode latest pointer for {id}: {e}")
                })?;
                pointers.insert(id, version);
            } else if let Some((id, version)) = crate::keys::parse_object_versioned_key(&key) {
                let mut object: StoredObject = bcs::from_bytes(&bytes)
                    .map_err(|e| anyhow::anyhow!("failed to decode object {id}@{version}: {e}"))?;
                if object.id != id {
                    object.id = id.clone();
                }
                object.normalize_owner();
                versioned.entry(id).or_default().insert(version, object);
            }
        }

        let mut objects_map: BTreeMap<String, StoredObject> = BTreeMap::new();
        for (id, version) in pointers {
            let object = versioned
                .get(&id)
                .and_then(|by_version| by_version.get(&version))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Latest-version pointer for {id} names missing version {version}"
                    )
                })?
                .clone();
            objects_map.insert(id, object);
        }

        Ok(Self {
            state: Arc::new(RwLock::new(InnerState { objects: objects_map, generation: 0 })),
            persistent: Some(store),
        })
    }

    /// Returns a boxed object store backed by the given persistent store, or in-memory under Miri.
    pub fn boxed_with_store(store: Arc<PersistentStore>) -> Result<Box<dyn ObjectStore>> {
        if cfg!(miri) {
            return Ok(Self::boxed_inmemory());
        }
        Ok(Box::new(Self::new_with_store(store)?))
    }

    /// Replaces the cached copy of `obj`. Persistent state and the owner /
    /// object indexes are left alone: the id and owner are unchanged when a
    /// resource is mutated in place.
    fn refresh_cached_object(&self, mut obj: StoredObject) {
        obj.normalize_owner();
        let id = obj.id.clone();
        {
            let mut state = crate::sync::rw_write_or_recover(&self.state);
            state.objects.insert(id, obj);
            state.generation = state.generation.wrapping_add(1);
        }
    }

    /// Load the current object from the store through its latest-version
    /// pointer (fail-closed on a dangling/mismatched pointer; no pointer
    /// means the object is absent).
    fn load_current_object(
        store: &PersistentStore,
        canonical_id: &str,
    ) -> Result<Option<StoredObject>, ObjectStorageError> {
        if let Some(version) = store.load::<u64>(&crate::keys::object_latest_key(canonical_id))? {
            let object = store
                .load::<StoredObject>(&crate::keys::object_versioned_key(canonical_id, version))?
                .ok_or_else(|| {
                    ObjectStorageError::PersistenceError(anyhow::anyhow!(
                        "Latest-version pointer for {canonical_id} names missing version {version}"
                    ))
                })?;
            if crate::ids::canonical_object_id(&object.id).as_deref() != Some(canonical_id)
                || object.version != version
            {
                return Err(ObjectStorageError::PersistenceError(anyhow::anyhow!(
                    "Versioned object entry for {canonical_id}@{version} has mismatched payload"
                )));
            }
            return Ok(Some(object));
        }
        Ok(None)
    }

    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError> {
        // Single spelling: canonicalize once, then exact lookups. An id that
        // does not canonicalize never names an object.
        let Some(canonical_id) = crate::ids::canonical_object_id(id) else {
            return Ok(None);
        };
        let observed_generation = {
            let state = crate::sync::rw_read_or_recover(&self.state);
            if let Some(obj) = state.objects.get(&canonical_id) {
                let mut obj = obj.clone();
                obj.normalize_owner();
                return Ok(Some(obj));
            }
            state.generation
        };

        if let Some(store) = &self.persistent
            && let Some(mut obj) = Self::load_current_object(store, &canonical_id)?
        {
            obj.normalize_owner();
            let mut write_state = crate::sync::rw_write_or_recover(&self.state);
            // Double-check: another thread may have cached it while we were
            // loading from the persistent store (IO happened outside the lock).
            if let Some(cached) = write_state.objects.get(&canonical_id) {
                let mut cached = cached.clone();
                cached.normalize_owner();
                return Ok(Some(cached));
            }
            // A delete/store happened while we were loading: the loaded value
            // is stale. Re-read under the lock instead of returning it (which
            // could resurrect a deleted object).
            if write_state.generation != observed_generation {
                return Ok(Self::load_current_object(store, &canonical_id)?.map(|mut fresh| {
                    fresh.normalize_owner();
                    fresh
                }));
            }
            write_state.objects.insert(canonical_id, obj.clone());
            return Ok(Some(obj));
        }
        Ok(None)
    }

    #[cfg(test)]
    fn get_objects_by_owner(&self, owner: &AccountAddress) -> Vec<StoredObject> {
        let state = crate::sync::rw_read_or_recover(&self.state);
        let mut results: Vec<_> = state
            .objects
            .values()
            .filter(|obj| {
                matches!(obj.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    && obj.owner_address() == Some(*owner)
            })
            .cloned()
            .collect();
        results.sort_by(|a, b| a.id.cmp(&b.id));
        results
    }

    fn count(&self) -> usize {
        crate::sync::rw_read_or_recover(&self.state).objects.len()
    }

    fn clear_cache(&self) -> Result<(), ObjectStorageError> {
        let mut state = crate::sync::rw_write_or_recover(&self.state);
        // Invalidate in-flight loads: they must not re-cache pre-clear values.
        state.generation = state.generation.wrapping_add(1);
        state.objects.clear();
        Ok(())
    }
}

impl ObjectStorage {
    /// Run a store retention prune and invalidate the cache generation when
    /// anything was deleted. No persistent store means nothing to prune.
    fn prune_with(
        &self,
        prune: impl FnOnce(&PersistentStore) -> anyhow::Result<usize>,
    ) -> Result<usize, ObjectStorageError> {
        let Some(store) = &self.persistent else {
            return Ok(0);
        };
        let count = prune(store).map_err(ObjectStorageError::PersistenceError)?;
        if count > 0 {
            let mut state = crate::sync::rw_write_or_recover(&self.state);
            state.generation = state.generation.wrapping_add(1);
        }
        Ok(count)
    }

    /// Prune old versioned entries for one object, keeping the latest pointer
    /// version and up to `keep_history` older versions. Never deletes the
    /// latest pointer or its version. Returns number of pruned entries.
    pub fn prune_object_versions(
        &self,
        object_id: &str,
        keep_history: usize,
    ) -> Result<usize, ObjectStorageError> {
        self.prune_with(|store| store.prune_object_versions(object_id, keep_history))
    }

    /// Store-wide retention GC (single scan): prune every object's history
    /// to latest + `keep_history`, including deleted objects' orphans.
    pub fn prune_all_object_versions(
        &self,
        keep_history: usize,
    ) -> Result<usize, ObjectStorageError> {
        self.prune_with(|store| store.prune_all_object_versions(keep_history))
    }
}

impl ObjectStore for ObjectStorage {
    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError> {
        Self::get_object(self, id)
    }

    fn refresh_cached_object(&self, obj: StoredObject) {
        Self::refresh_cached_object(self, obj);
    }

    fn count(&self) -> usize {
        Self::count(self)
    }

    fn clear_cache(&self) -> Result<(), ObjectStorageError> {
        Self::clear_cache(self)
    }
}

#[cfg(test)]
#[path = "../tests/unit/object_storage_tests.rs"]
mod tests;
