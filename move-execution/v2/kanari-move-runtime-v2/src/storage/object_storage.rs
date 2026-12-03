// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object storage backend with persistent and in-memory implementations.

use crate::common::keys::owned_index_key;
use crate::storage::persistent_store::{PersistentStore, PersistentStoreError};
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
            ObjectStorageError::PersistenceError(e) => write!(f, "PersistenceError: {}", e),
        }
    }
}

impl std::error::Error for ObjectStorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ObjectStorageError::PersistenceError(e) => e.source(),
        }
    }
}

impl From<anyhow::Error> for ObjectStorageError {
    fn from(e: anyhow::Error) -> Self {
        ObjectStorageError::PersistenceError(e)
    }
}

impl From<PersistentStoreError> for ObjectStorageError {
    fn from(e: PersistentStoreError) -> Self {
        ObjectStorageError::PersistenceError(e.into())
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
    #[cfg(test)]
    fn count(&self) -> usize;
    fn clear(&self) -> Result<(), ObjectStorageError>;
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
    pub fn current_address_owner(&self) -> Option<AccountAddress> {
        self.owner_kind.address_account_strict()
    }

    /// Returns the owning address for address- and object-owned objects. The
    /// `owner` field is the parent object id's address for object owners.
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
}

pub struct ObjectStorage {
    state: Arc<RwLock<InnerState>>,
    persistent: Option<Arc<PersistentStore>>,
}

impl ObjectStorage {
    const OBJECT_INDEX_KEY: &'static str = "object_index";

    fn load_id_index(
        store: &PersistentStore,
        key: &[u8],
    ) -> Result<Vec<String>, ObjectStorageError> {
        let mut ids: Vec<String> = store.load(key)?.unwrap_or_default();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    fn encode_update<T: Serialize + ?Sized>(
        key: Vec<u8>,
        value: &T,
    ) -> Result<(Vec<u8>, Vec<u8>), ObjectStorageError> {
        let bytes = bcs::to_bytes(value)
            .map_err(|error| ObjectStorageError::PersistenceError(error.into()))?;
        Ok((key, bytes))
    }

    #[cfg(test)]
    fn load_owned_object_ids(
        store: &PersistentStore,
        owner: &AccountAddress,
    ) -> Result<Vec<String>, ObjectStorageError> {
        Self::load_id_index(store, &crate::common::keys::owned_objects_key(owner))
    }

    fn add_index_id(ids: &mut Vec<String>, id: &str) -> bool {
        match ids.binary_search_by(|existing| existing.as_str().cmp(id)) {
            Ok(_) => false,
            Err(pos) => {
                ids.insert(pos, id.to_string());
                true
            }
        }
    }

    fn remove_index_id(ids: &mut Vec<String>, id: &str) -> bool {
        match ids.binary_search_by(|existing| existing.as_str().cmp(id)) {
            Ok(pos) => {
                ids.remove(pos);
                true
            }
            Err(_) => false,
        }
    }

    fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(InnerState { objects: BTreeMap::new() })),
            persistent: None,
        }
    }

    /// Returns a boxed in-memory object store with no persistence.
    pub(crate) fn boxed_inmemory() -> Box<dyn ObjectStore> {
        Box::new(Self::new())
    }
}

impl Default for ObjectStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectStorage {
    /// Creates an ObjectStorage backed by the given persistent store, loading existing objects.
    pub(crate) fn new_with_store(store: Arc<PersistentStore>) -> Result<Self> {
        let mut objects_map: BTreeMap<String, StoredObject> = BTreeMap::new();

        if let Some(ids) = store.load::<Vec<String>>(Self::OBJECT_INDEX_KEY.as_bytes())? {
            for id in ids {
                let object_key = crate::common::keys::object_key(&id);
                let mut object = store.load::<StoredObject>(&object_key)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "object index references missing object {id}; refusing to start with a partial object cache"
                    )
                })?;
                object.normalize_owner();
                objects_map.insert(id, object);
            }
        }

        Ok(Self {
            state: Arc::new(RwLock::new(InnerState { objects: objects_map })),
            persistent: Some(store),
        })
    }

    /// Returns a boxed object store backed by the given persistent store, or in-memory under Miri.
    pub(crate) fn boxed_with_store(store: Arc<PersistentStore>) -> Result<Box<dyn ObjectStore>> {
        if cfg!(miri) {
            return Ok(Self::boxed_inmemory());
        }
        Ok(Box::new(Self::new_with_store(store)?))
    }

    fn store_object(&self, mut obj: StoredObject) -> Result<(), ObjectStorageError> {
        obj.normalize_owner();
        let id = obj.id.clone();
        let owner = obj.owner;
        let mut old_owner = None;
        let mut old_owner_kind = None;
        let transaction_guard = self.persistent.as_ref().map(|store| store.transaction_guard());

        {
            let state = kanari_types::sync::rw_read_or_recover(&self.state);
            if let Some(existing) = state.objects.get(&id) {
                old_owner = Some(existing.current_address_owner().unwrap_or(existing.owner));
                old_owner_kind = Some(existing.owner_kind.clone());
            }
        }

        if old_owner.is_none()
            && let Some(store) = &self.persistent
            && let Some(existing) =
                store.load::<StoredObject>(&crate::common::keys::object_key(&id))?
        {
            old_owner = Some(existing.current_address_owner().unwrap_or(existing.owner));
            old_owner_kind = Some(existing.owner_kind);
        }

        if let Some(store) = &self.persistent {
            let mut updates =
                vec![Self::encode_update(crate::common::keys::object_key(&id), &obj)?];

            let new_key = owned_index_key(&owner, &obj.owner_kind);
            let old_key = old_owner
                .zip(old_owner_kind.as_ref())
                .and_then(|(old, kind)| owned_index_key(&old, kind));
            if old_key != new_key {
                if let Some(old_key) = old_key {
                    let mut old_ids = Self::load_id_index(store, &old_key)?;
                    if Self::remove_index_id(&mut old_ids, &id) {
                        updates.push(Self::encode_update(old_key, &old_ids)?);
                    }
                }
                if let Some(new_key) = new_key {
                    let mut new_ids = Self::load_id_index(store, &new_key)?;
                    if Self::add_index_id(&mut new_ids, &id) {
                        updates.push(Self::encode_update(new_key, &new_ids)?);
                    }
                }
            }

            let mut ids = Self::load_id_index(store, Self::OBJECT_INDEX_KEY.as_bytes())?;
            if Self::add_index_id(&mut ids, &id) {
                updates
                    .push(Self::encode_update(Self::OBJECT_INDEX_KEY.as_bytes().to_vec(), &ids)?);
            }
            store.apply_raw_changes(&updates, &[])?;
        }

        // Publish to the live cache only after every persistent write succeeded.
        kanari_types::sync::rw_write_or_recover(&self.state).objects.insert(id, obj);

        drop(transaction_guard);
        Ok(())
    }

    /// Replaces the cached copy of `obj`. Persistent state and the owner /
    /// object indexes are left alone: the id and owner are unchanged when a
    /// resource is mutated in place.
    fn refresh_cached_object(&self, mut obj: StoredObject) {
        obj.normalize_owner();
        let id = obj.id.clone();
        kanari_types::sync::rw_write_or_recover(&self.state).objects.insert(id, obj);
    }

    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError> {
        // Single spelling: canonicalize once, then exact lookups. An id that
        // does not canonicalize never names an object.
        let Some(canonical_id) = crate::common::ids::canonical_object_id(id) else {
            return Ok(None);
        };
        {
            let state = kanari_types::sync::rw_read_or_recover(&self.state);
            if let Some(obj) = state.objects.get(&canonical_id) {
                let mut obj = obj.clone();
                obj.normalize_owner();
                return Ok(Some(obj));
            }
        }

        if let Some(store) = &self.persistent
            && let Some(mut obj) =
                store.load::<StoredObject>(&crate::common::keys::object_key(&canonical_id))?
        {
            obj.normalize_owner();
            let mut write_state = kanari_types::sync::rw_write_or_recover(&self.state);
            write_state.objects.insert(canonical_id, obj.clone());
            return Ok(Some(obj));
        }
        Ok(None)
    }

    #[cfg(test)]
    fn get_objects_by_owner(&self, owner: &AccountAddress) -> Vec<StoredObject> {
        if let Some(store) = &self.persistent {
            let ids = Self::load_owned_object_ids(store, owner).unwrap_or_default();
            let mut results = Vec::with_capacity(ids.len());
            for id in ids {
                if let Ok(Some(obj)) = self.get_object(&id) {
                    results.push(obj);
                }
            }
            results.sort_by(|a, b| a.id.cmp(&b.id));
            return results;
        }

        let state = kanari_types::sync::rw_read_or_recover(&self.state);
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
        let mut old_object = None;
        let transaction_guard = self.persistent.as_ref().map(|store| store.transaction_guard());

        {
            let state = kanari_types::sync::rw_read_or_recover(&self.state);
            if let Some(obj) = state.objects.get(id) {
                old_object = Some(obj.clone());
            }
        }

        if let Some(store) = &self.persistent {
            if old_object.is_none() {
                old_object = store.load::<StoredObject>(&crate::common::keys::object_key(id))?;
            }
            let mut updates = Vec::new();
            let deletes = vec![crate::common::keys::object_key(id)];

            if let Some(object) = &old_object
                && let Some(owner_key) = owned_index_key(&object.owner, &object.owner_kind)
            {
                let mut ids = Self::load_id_index(store, &owner_key)?;
                if Self::remove_index_id(&mut ids, id) {
                    updates.push(Self::encode_update(owner_key, &ids)?);
                }
            }

            let mut ids = Self::load_id_index(store, Self::OBJECT_INDEX_KEY.as_bytes())?;
            if Self::remove_index_id(&mut ids, id) {
                updates
                    .push(Self::encode_update(Self::OBJECT_INDEX_KEY.as_bytes().to_vec(), &ids)?);
            }
            store.apply_raw_changes(&updates, &deletes)?;
        }

        // Keep the old cache entry available if persistence failed above.
        kanari_types::sync::rw_write_or_recover(&self.state).objects.remove(id);

        drop(transaction_guard);
        Ok(())
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        kanari_types::sync::rw_read_or_recover(&self.state).objects.len()
    }

    fn clear(&self) -> Result<(), ObjectStorageError> {
        let mut state = kanari_types::sync::rw_write_or_recover(&self.state);
        state.objects.clear();
        Ok(())
    }
}

impl ObjectStore for ObjectStorage {
    fn store_object(&self, obj: StoredObject) -> Result<(), ObjectStorageError> {
        ObjectStorage::store_object(self, obj)
    }

    fn get_object(&self, id: &str) -> Result<Option<StoredObject>, ObjectStorageError> {
        ObjectStorage::get_object(self, id)
    }

    fn delete_object(&self, id: &str) -> Result<(), ObjectStorageError> {
        ObjectStorage::delete_object(self, id)
    }

    fn refresh_cached_object(&self, obj: StoredObject) {
        ObjectStorage::refresh_cached_object(self, obj);
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        ObjectStorage::count(self)
    }

    fn clear(&self) -> Result<(), ObjectStorageError> {
        ObjectStorage::clear(self)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/object_storage_tests.rs"]
mod tests;
