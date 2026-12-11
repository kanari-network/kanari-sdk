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
        self.read_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_vec(), raw.clone());
        raw.as_ref().map(|bytes| bcs::from_bytes(bytes).map_err(Into::into)).transpose()
    }

    fn module_key(module_id: &ModuleId) -> String {
        crate::keys::module_key(module_id.address(), module_id.name().as_str())
    }

    fn framework_manifest_key(name: &str) -> String {
        format!("framework_manifest:{name}")
    }

    fn framework_hash_key(name: &str) -> String {
        format!("framework_hash:{name}")
    }

    fn object_key(object_id: &AccountAddress) -> String {
        format!("object:{}", kanari_types::object::object_id_for_address(object_id))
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

    /// Delete a module blob and its index entry (mirror of `save_module`).
    pub fn delete_module(&self, module_id: &ModuleId) -> Result<()> {
        let key = Self::module_key(module_id);
        self.store.delete(key.as_bytes())?;
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.remove(key.as_bytes());
            cache.remove(Self::MODULE_INDEX_KEY);
        }
        Ok(())
    }

    /// Persist framework manifest + hash for operational safety / debugging.
    pub fn save_framework_manifest(
        &self,
        name: &str,
        manifest: &Vec<(String, String)>,
        hash_hex: &str,
    ) -> Result<()> {
        let manifest_key = Self::framework_manifest_key(name);
        let hash_key = Self::framework_hash_key(name);
        self.store.save(manifest_key.as_bytes(), manifest)?;
        self.store.save(hash_key.as_bytes(), &hash_hex.to_string())?;
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.remove(manifest_key.as_bytes());
            cache.remove(hash_key.as_bytes());
        }
        Ok(())
    }

    /// Load a previously persisted framework hash (if any).
    pub fn try_get_framework_hash(&self, name: &str) -> Result<Option<String>> {
        let hash_key = Self::framework_hash_key(name);
        Ok(self.store.load::<String>(hash_key.as_bytes())?)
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
        self.load_with_overlay(key.as_bytes())
    }

    /// Load object payload bytes from the stored `CreatedObject` wrapper.
    #[cfg(test)]
    pub fn try_get_object(&self, object_id: &AccountAddress) -> Result<Option<Vec<u8>>> {
        Ok(self.try_get_stored_object(object_id)?.map(|object| object.data))
    }

    /// Load the full stored object metadata and payload for object-native execution.
    pub fn try_get_stored_object(
        &self,
        object_id: &AccountAddress,
    ) -> Result<Option<StoredObject>> {
        let obj_key = Self::object_key(object_id);
        self.load_with_overlay::<StoredObject>(obj_key.as_bytes())
    }
}

#[cfg(test)]
#[path = "../tests/unit/move_vm_state_tests.rs"]
mod tests;
