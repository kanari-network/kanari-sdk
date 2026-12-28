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
pub trait ObjectStore: Send + Sync {
    fn store_object(&self, obj: StoredObject) -> Result<(), ObjectStorageError>;
    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError>;
    fn delete_object(&self, id: &str) -> Result<(), ObjectStorageError>;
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
    // Persisted object-derived indexes (object_index, owned_objects:, ...)
    // were removed from this backend: canonical `object:` records are the
    // single authority (the v2 runtime treats them the same way). Keeping a
    // second persisted owner of the same keys allowed cross-writer
    // inconsistency ("object index references missing object"). The cache
    // and owner views below are rebuilt from object records instead.

    fn encode_update<T: Serialize + ?Sized>(
        key: Vec<u8>,
        value: &T,
    ) -> Result<(Vec<u8>, Vec<u8>), ObjectStorageError> {
        let bytes = bcs::to_bytes(value)
            .map_err(|error| ObjectStorageError::PersistenceError(error.into()))?;
        Ok((key, bytes))
    }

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
        let mut objects_map: BTreeMap<String, StoredObject> = BTreeMap::new();

        let object_prefix = crate::keys::OBJECT_KEY_PREFIX;
        for (key, bytes) in store.logical_entries_filtered(|k| k.starts_with(object_prefix))? {
            let raw_id = std::str::from_utf8(&key[object_prefix.len()..])
                .map_err(|_| anyhow::anyhow!("object key is not valid UTF-8"))?;
            // The cache is queried by canonical id only: normalize legacy
            // spellings so every record is reachable (a non-canonical key
            // would otherwise be counted but never served).
            let id = crate::ids::canonical_object_id(raw_id)
                .ok_or_else(|| anyhow::anyhow!("object record has an invalid key: {raw_id}"))?;
            let mut object: StoredObject = bcs::from_bytes(&bytes)
                .map_err(|e| anyhow::anyhow!("failed to decode object {id}: {e}"))?;
            if object.id != id {
                // The payload id must agree with its key; a raw/short spelling
                // is normalized to the canonical one.
                object.id = id.clone();
            }
            object.normalize_owner();
            if objects_map.insert(id.clone(), object).is_some() {
                anyhow::bail!("duplicate object record for {id} (raw key {raw_id})");
            }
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

    fn store_object(&self, mut obj: StoredObject) -> Result<(), ObjectStorageError> {
        obj.normalize_owner();
        // Single spelling: an id that does not canonicalize never names an object.
        let Some(id) = crate::ids::canonical_object_id(&obj.id) else {
            return Err(ObjectStorageError::PersistenceError(anyhow::anyhow!(
                "invalid object id: {}",
                obj.id
            )));
        };
        obj.id = id.clone();
        let transaction_guard = self.persistent.as_ref().map(|store| store.transaction_guard());

        if let Some(store) = &self.persistent {
            // Object record is the single authority; no derived index is persisted.
            let updates = vec![Self::encode_update(crate::keys::object_key(&id), &obj)?];
            store.apply_raw_changes(&updates, &[])?;
        }

        // Publish to the live cache only after the persistent write succeeded.
        {
            let mut state = crate::sync::rw_write_or_recover(&self.state);
            state.objects.insert(id, obj);
            state.generation = state.generation.wrapping_add(1);
        }

        drop(transaction_guard);
        Ok(())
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
            && let Some(mut obj) =
                store.load::<StoredObject>(&crate::keys::object_key(&canonical_id))?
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
                return Ok(store
                    .load::<StoredObject>(&crate::keys::object_key(&canonical_id))?
                    .map(|mut fresh| {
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

    fn delete_object(&self, id: &str) -> Result<(), ObjectStorageError> {
        // Single spelling: an id that does not canonicalize never names an object.
        let Some(id) = crate::ids::canonical_object_id(id) else {
            return Ok(());
        };
        let transaction_guard = self.persistent.as_ref().map(|store| store.transaction_guard());

        if let Some(store) = &self.persistent {
            // Object record is the single authority; no derived index is persisted.
            store.apply_raw_changes(&[], &[crate::keys::object_key(&id)])?;
        }

        // Keep the old cache entry available if persistence failed above.
        {
            let mut state = crate::sync::rw_write_or_recover(&self.state);
            state.objects.remove(&id);
            state.generation = state.generation.wrapping_add(1);
        }

        drop(transaction_guard);
        Ok(())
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

impl ObjectStore for ObjectStorage {
    fn store_object(&self, obj: StoredObject) -> Result<(), ObjectStorageError> {
        Self::store_object(self, obj)
    }

    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError> {
        Self::get_object(self, id)
    }

    fn delete_object(&self, id: &str) -> Result<(), ObjectStorageError> {
        Self::delete_object(self, id)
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
