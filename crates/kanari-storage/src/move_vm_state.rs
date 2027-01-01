// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Move VM state adapter bridging the VM resolver to Kanari storage.

use anyhow::{Context, Result};
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::ModuleId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::object_storage::StoredObject;
use crate::persistent_store::PersistentStore;
use crate::state_view::{StateViewRef, overlay_view};

type ReadCache = Arc<Mutex<HashMap<Vec<u8>, Option<Vec<u8>>>>>;
/// `(canonical module key, Some(bytes) to write / None to delete)`.
pub type PendingFrameworkUpdate = (Vec<u8>, Option<Vec<u8>>);

/// Persistent storage wrapper for Move modules and framework metadata.
#[derive(Clone)]
#[allow(clippy::upper_case_acronyms)]
pub struct MoveVMState {
    store: Arc<PersistentStore>,
    overlay: Option<StateViewRef>,
    read_cache: ReadCache,
}

impl MoveVMState {
    const MODULE_INDEX_KEY: &'static [u8] = b"module_index";
    /// Staged framework writes live under `meta:` so they are invisible to the
    /// canonical state root until a checkpoint commits them.
    const PENDING_FRAMEWORK_SET_PREFIX: &'static [u8] = b"meta:pending_framework:set:";
    const PENDING_FRAMEWORK_DEL_PREFIX: &'static [u8] = b"meta:pending_framework:del:";

    fn pending_set_key(module_key: &[u8]) -> Vec<u8> {
        let mut key = Self::PENDING_FRAMEWORK_SET_PREFIX.to_vec();
        key.extend_from_slice(module_key);
        key
    }

    fn pending_del_key(module_key: &[u8]) -> Vec<u8> {
        let mut key = Self::PENDING_FRAMEWORK_DEL_PREFIX.to_vec();
        key.extend_from_slice(module_key);
        key
    }

    /// Canonical module bytes, ignoring any staged upgrade. Compatibility
    /// checks must compare against what is actually committed.
    pub fn try_get_canonical_module(&self, module_id: &ModuleId) -> Result<Option<Vec<u8>>> {
        let key = Self::module_key(module_id);
        match self.store.load_raw(key.as_bytes())? {
            Some(bytes) => Ok(Some(bcs::from_bytes(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Whether framework writes must be staged for a later checkpoint.
    ///
    /// Only a persistent store that already carries chain modules is an
    /// upgrade. Fresh genesis and in-memory/test stores keep the direct path:
    /// their framework set is the embedded one and no checkpoint boundary
    /// separates the write from the state that reads it.
    pub fn should_stage_framework_updates(&self) -> Result<bool> {
        // A disk-backed store with an initialized module set has a checkpoint
        // boundary and must stage replacements until that boundary commits.
        // Fresh/in-memory stores still need direct writes during genesis.
        if self.store.is_in_memory() {
            return Ok(false);
        }
        Ok(!self.get_all_module_ids()?.is_empty())
    }

    /// Effective staged value for a canonical key: `Some(Some(bytes))` for a
    /// staged write, `Some(None)` for a staged delete, `None` when unstaged.
    pub fn pending_framework_entry(&self, key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        if !key.starts_with(b"module:") {
            return Ok(None);
        }
        if let Some(bytes) = self.store.load::<Vec<u8>>(&Self::pending_set_key(key))? {
            return Ok(Some(Some(bytes)));
        }
        if self.store.load_raw(&Self::pending_del_key(key))?.is_some() {
            return Ok(Some(None));
        }
        Ok(None)
    }

    /// Stage a framework module write for the next checkpoint instead of
    /// mutating canonical state immediately.
    pub fn stage_framework_module(&self, module_id: &ModuleId, blob: &[u8]) -> Result<()> {
        let key = Self::module_key(module_id);
        // Publish the replacement and remove the opposite tombstone in one
        // backend transaction. Two separate writes create a crash window in
        // which recovery could observe an ambiguous staged state.
        let set_key = Self::pending_set_key(key.as_bytes());
        let del_key = Self::pending_del_key(key.as_bytes());
        let encoded = bcs::to_bytes(&blob.to_vec())?;
        self.store.apply_raw_changes(&[(set_key, encoded)], &[del_key])?;
        self.invalidate_read_cache_keys([key.as_bytes()]);
        Ok(())
    }

    /// Stage a framework module deletion for the next checkpoint.
    pub fn stage_framework_delete(&self, module_id: &ModuleId) -> Result<()> {
        let key = Self::module_key(module_id);
        let marker: &[u8] = &[];
        let set_key = Self::pending_set_key(key.as_bytes());
        let del_key = Self::pending_del_key(key.as_bytes());
        let encoded = bcs::to_bytes(&marker.to_vec())?;
        self.store.apply_raw_changes(&[(del_key, encoded)], &[set_key])?;
        self.invalidate_read_cache_keys([key.as_bytes()]);
        Ok(())
    }

    /// Staged framework writes as canonical `module:` key updates/deletes.
    pub fn pending_framework_updates(&self) -> Result<Vec<PendingFrameworkUpdate>> {
        let mut updates = Vec::new();
        for key in self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_SET_PREFIX)? {
            let module_key = key
                .strip_prefix(Self::PENDING_FRAMEWORK_SET_PREFIX)
                .ok_or_else(|| anyhow::anyhow!("invalid staged framework key"))?
                .to_vec();
            let bytes = self
                .store
                .load::<Vec<u8>>(&key)?
                .ok_or_else(|| anyhow::anyhow!("staged framework module vanished"))?;
            updates.push((module_key, Some(bytes)));
        }
        for key in self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_DEL_PREFIX)? {
            let module_key = key
                .strip_prefix(Self::PENDING_FRAMEWORK_DEL_PREFIX)
                .ok_or_else(|| anyhow::anyhow!("invalid staged framework delete key"))?
                .to_vec();
            updates.push((module_key, None));
        }
        updates.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(updates)
    }

    /// Drop staging after the checkpoint carrying it commits.
    pub fn clear_pending_framework_updates(&self) -> Result<()> {
        let mut keys = self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_SET_PREFIX)?;
        keys.extend(self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_DEL_PREFIX)?);
        self.store.apply_raw_changes(&[], &keys)?;
        self.invalidate_module_read_cache();
        Ok(())
    }

    /// Use an already-open persistent store shared with the chain state.
    pub fn new(store: Arc<PersistentStore>) -> Self {
        Self { store, overlay: None, read_cache: Arc::new(Mutex::new(HashMap::new())) }
    }

    /// Return the shared backing store so callers can create isolated runtime caches
    /// over the same canonical module database.
    #[must_use]
    pub fn store(&self) -> Arc<PersistentStore> {
        self.store.clone()
    }

    /// Create an in-memory `MoveVMState` for testing or Miri (no filesystem ops).
    pub fn new_in_memory() -> Result<Self> {
        let store = PersistentStore::open_in_memory()?;
        Ok(Self {
            store: Arc::new(store),
            overlay: None,
            read_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Open default store for Move VM state.
    pub fn open_default() -> Result<Self> {
        // Allow an explicit Move VM DB path override.
        let db_path = std::env::var("KANARI_MOVE_VM_DB").ok().map(PathBuf::from);
        let store = PersistentStore::open_with_path(db_path)?;
        Ok(Self {
            store: Arc::new(store),
            overlay: None,
            read_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Attach an execution state view (flat overlay or multi-version view).
    /// Reads consult the view before the read cache and the persistent
    /// store, so installed multi-version entries always win over cached
    /// base values.
    #[must_use]
    pub fn with_overlay(&self, overlay: Option<StateViewRef>) -> Self {
        Self { store: self.store.clone(), overlay, read_cache: self.read_cache.clone() }
    }

    /// Attach a flat overlay map, kept for callers that still materialize
    /// snapshots. New execution paths should pass a [`StateViewRef`] to
    /// [`Self::with_overlay`] instead.
    #[must_use]
    pub fn with_state_overlay(&self, overlay: Option<crate::StateOverlay>) -> Self {
        self.with_overlay(overlay_view(overlay))
    }

    /// Invalidate specific read-cache keys after direct store writes.
    pub fn invalidate_read_cache_keys<I, K>(&self, keys: I)
    where
        I: IntoIterator<Item = K>,
        K: AsRef<[u8]>,
    {
        if let Ok(mut cache) = self.read_cache.lock() {
            for key in keys {
                cache.remove(key.as_ref());
            }
        }
    }

    fn load_with_overlay<T: serde::de::DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        if let Some(view) = &self.overlay
            && let Some(value) = view.get(key)
        {
            return value
                .as_ref()
                .map(|bytes| bcs::from_bytes(bytes).map_err(Into::into))
                .transpose();
        }
        if let Some(cached) = self
            .read_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
        {
            return cached
                .as_ref()
                .map(|bytes| bcs::from_bytes(bytes).map_err(Into::into))
                .transpose();
        }
        let raw = self.store.load_raw(key)?;
        // Never cache misses: a negative entry recorded before a module
        // lands in the store (e.g. probed during its own publish execution)
        // would otherwise poison every later load on this worker for the
        // process lifetime, because the chain-state apply path writes
        // module blobs directly to the store without going through
        // `save_module`'s cache invalidation.
        if raw.is_some() {
            self.read_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.to_vec(), raw.clone());
        }
        raw.as_ref().map(|bytes| bcs::from_bytes(bytes).map_err(Into::into)).transpose()
    }

    fn module_key(module_id: &ModuleId) -> String {
        crate::keys::module_key(module_id.address(), module_id.name().as_str())
    }

    /// Drop cached module entries so post-commit refresh observes the
    /// blobs the chain state just committed (which bypass `save_module`).
    pub fn invalidate_module_read_cache(&self) {
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.retain(|key, _| !key.starts_with(b"module:"));
        }
    }

    fn parse_module_key(key: &str) -> Option<ModuleId> {
        let parts: Vec<&str> = key.splitn(3, ':').collect();
        if parts.len() != 3 {
            return None;
        }
        let addr = AccountAddress::from_hex_literal(parts[1]).ok()?;
        let ident = Identifier::new(parts[2]).ok()?;
        Some(ModuleId::new(addr, ident))
    }

    /// Save a module blob keyed by module id.
    pub fn save_module(&self, module_id: &ModuleId, blob: &[u8]) -> Result<()> {
        let key = Self::module_key(module_id);
        self.store.save(key.as_bytes(), blob)?;
        // Invalidate cache entries affected by module publish.
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.remove(key.as_bytes());
            cache.remove(Self::MODULE_INDEX_KEY);
        }
        Ok(())
    }

    /// Delete a module blob (mirror of `save_module`).
    pub fn delete_module(&self, module_id: &ModuleId) -> Result<()> {
        let key = Self::module_key(module_id);
        self.store.delete(key.as_bytes())?;
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.remove(key.as_bytes());
            cache.remove(Self::MODULE_INDEX_KEY);
        }
        Ok(())
    }

    /// Get all module IDs available in this store.
    ///
    /// The persisted `module_index` list is no longer maintained (derived
    /// indexes are memory-resident in the chain state), so membership
    /// derives from live records: Package objects (the chain publish path,
    /// including PTB Publish which never persisted a runtime index) plus
    /// module blobs present in the store (runtime-direct framework loads
    /// have blobs without Package objects). Any attached view's
    /// inserts/tombstones apply on top of both.
    pub fn get_all_module_ids(&self) -> Result<Vec<ModuleId>> {
        use kanari_types::package::{Package, PackageModule};

        let objects = crate::state_view::live_objects(&self.store, self.overlay.as_ref())?;

        let mut module_keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (id, object) in &objects {
            if !PackageModule::is_package_type(&object.type_name) {
                continue;
            }
            let package: Package = bcs::from_bytes(&object.data)
                .with_context(|| format!("Malformed Package object {id}"))?;
            for name in &package.modules {
                module_keys.insert(crate::keys::module_key(&package.publisher, name));
            }
        }
        // Runtime-only stores (framework loading straight into MoveVMState)
        // hold module blobs without Package objects; blob presence in the
        // store/view is the other authoritative signal for availability.
        for (key, _) in self.store.logical_entries_filtered(|k| k.starts_with(b"module:"))? {
            if let Ok(key_str) = std::str::from_utf8(&key) {
                module_keys.insert(key_str.to_string());
            }
        }
        for key in self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_SET_PREFIX)? {
            if let Some(raw) = key.strip_prefix(Self::PENDING_FRAMEWORK_SET_PREFIX)
                && let Ok(key_str) = std::str::from_utf8(raw)
            {
                module_keys.insert(key_str.to_string());
            }
        }
        for key in self.store.list_raw_keys_with_prefix(Self::PENDING_FRAMEWORK_DEL_PREFIX)? {
            if let Some(raw) = key.strip_prefix(Self::PENDING_FRAMEWORK_DEL_PREFIX)
                && let Ok(key_str) = std::str::from_utf8(raw)
            {
                module_keys.remove(key_str);
            }
        }
        if let Some(view) = &self.overlay {
            for (key, value) in view.materialize() {
                let Ok(key_str) = std::str::from_utf8(&key) else {
                    continue;
                };
                if !key_str.starts_with("module:") {
                    continue;
                }
                match value {
                    Some(_) => {
                        module_keys.insert(key_str.to_string());
                    }
                    None => {
                        module_keys.remove(key_str);
                    }
                }
            }
        }
        let mut modules = Vec::new();
        for key in module_keys {
            if let Some(module_id) = Self::parse_module_key(&key) {
                modules.push(module_id);
            }
        }
        Ok(modules)
    }

    /// Get module bytecode from persistent storage without hiding backend errors.
    pub fn try_get_module(&self, module_id: &ModuleId) -> Result<Option<Vec<u8>>> {
        let key = Self::module_key(module_id);
        // A staged framework upgrade is the effective view until a checkpoint
        // commits it. Deletes hide the canonical blob; writes shadow it.
        if let Some(bytes) = self.store.load::<Vec<u8>>(&Self::pending_set_key(key.as_bytes()))? {
            return Ok(Some(bytes));
        }
        if self.store.load_raw(&Self::pending_del_key(key.as_bytes()))?.is_some() {
            return Ok(None);
        }
        self.load_with_overlay(key.as_bytes())
    }

    /// Load object payload bytes from the stored `CreatedObject` wrapper.
    #[cfg(test)]
    pub fn try_get_object(&self, object_id: &AccountAddress) -> Result<Option<Vec<u8>>> {
        Ok(self.try_get_stored_object(object_id)?.map(|object| object.data))
    }

    /// Load the full stored object metadata and payload for object-native execution.
    ///
    /// The immutable versioned entry named by the latest pointer is the
    /// only authority (fail-closed if dangling; no pointer means absent).
    pub fn try_get_stored_object(
        &self,
        object_id: &AccountAddress,
    ) -> Result<Option<StoredObject>> {
        let id = kanari_types::object::object_id_for_address(object_id);
        // A pointer tombstone in the attached view (speculative delete in
        // this wave) is authoritative: the object is absent even though a
        // committed entry still exists in the store.
        if let Some(view) = &self.overlay
            && view.get(&crate::keys::object_latest_key(&id)) == Some(None)
        {
            return Ok(None);
        }
        if let Some(version) =
            self.load_with_overlay::<u64>(&crate::keys::object_latest_key(&id))?
        {
            let object = self
                .load_with_overlay::<StoredObject>(&crate::keys::object_versioned_key(
                    &id, version,
                ))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Latest-version pointer for {id} names missing version {version}"
                    )
                })?;
            anyhow::ensure!(
                kanari_types::object::canonical_object_id(&object.id).as_deref()
                    == Some(id.as_str())
                    && object.version == version,
                "Versioned object entry for {id}@{version} has mismatched payload"
            );
            return Ok(Some(object));
        }
        Ok(None)
    }
}

#[cfg(test)]
#[path = "../tests/unit/move_vm_state_tests.rs"]
mod tests;
