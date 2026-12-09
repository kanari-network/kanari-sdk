// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Derived index lists (owners, owned objects, collections).

use super::{
    BTreeMap, BTreeSet, Context, OWNER_INDEX_KEY, ObjectOwnerKind, PACKAGE_INDEX_KEY, Result,
    StateManager, StoredObject, canonical_object_id, collection_members_key, ensure,
    owned_index_key,
};

impl StateManager {
    /// Remove `object_index` entries that no longer have a backing object record.
    /// This keeps index/object invariants consistent when external persistence
    /// paths (runtime object storage) updated objects directly.
    pub(crate) fn prune_stale_object_index(&mut self) -> Result<()> {
        let ids = self.load_index_list(b"object_index")?;
        if ids.is_empty() {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(ids.len());
        let mut changed = false;
        for id in ids {
            let canonical = Self::canonical_owned_object_id(&id);
            let exists = self.read_stored_object(&canonical)?.is_some();
            if exists {
                kept.push(canonical);
            } else {
                changed = true;
            }
        }
        if changed {
            self.save_internal(b"object_index", &kept)?;
        }
        Ok(())
    }

    pub(crate) fn load_index_list(&self, key: &[u8]) -> Result<Vec<String>> {
        if let Some(cached) = self.index_cache.get(key) {
            // Cache sets are unordered hash sets; preserve the sorted-list
            // contract at this boundary.
            let mut ids: Vec<String> = cached.iter().cloned().collect();
            ids.sort_unstable();
            return Ok(ids);
        }
        Ok(self.load_internal(key)?.unwrap_or_default())
    }

    /// Serialize a cached index set with deterministic (sorted) BCS bytes,
    /// identical to the previous BTreeSet-backed encoding.
    fn serialize_index_set(set: &ahash::AHashSet<String>) -> Result<Vec<u8>> {
        let mut ids: Vec<&String> = set.iter().collect();
        ids.sort_unstable();
        Ok(bcs::to_bytes(&ids)?)
    }

    /// Read an index as a set through the write buffer. Index mutators use this
    /// so repeated additions in one batch do not rebuild the whole list per tx.
    pub(crate) fn load_index_set_cached(
        &mut self,
        key: &[u8],
    ) -> Result<&mut ahash::AHashSet<String>> {
        if !self.index_cache.contains_key(key) {
            let ids: Vec<String> = self.load_internal(key)?.unwrap_or_default();
            self.index_cache.insert(key.to_vec(), ids.into_iter().collect());
        }
        Ok(self.index_cache.get_mut(key).expect("index cache entry was just ensured"))
    }

    /// Persist the cached set immediately, or mark it for one flush at the end
    /// of the current index batch.
    pub(crate) fn mark_index_dirty(&mut self, key: &[u8]) -> Result<()> {
        if self.index_batch_depth == 0 {
            self.dirty_indexes.remove(key);
            // BCS encodes a set and a vec identically (length + elements in
            // iteration order), so serialize the cached set in place instead
            // of cloning every id into a temporary Vec first.
            match self.index_cache.remove(key) {
                Some(set) => {
                    let result = Self::serialize_index_set(&set).map(|bytes| {
                        std::sync::Arc::make_mut(&mut self.overlay)
                            .insert(key.to_vec(), Some(bytes));
                    });
                    self.index_cache.insert(key.to_vec(), set);
                    result?;
                }
                None => {
                    self.save_internal_without_index_invalidation(key, &Vec::<String>::new())?;
                }
            }
        } else {
            self.dirty_indexes.insert(key.to_vec());
        }
        Ok(())
    }

    /// Buffer derived-index writes for one batch apply. Every object write still
    /// goes through the overlay immediately; only the derived lists are folded
    /// once per batch instead of once per transaction.
    pub const fn begin_index_batch(&mut self) {
        self.index_batch_depth = self.index_batch_depth.saturating_add(1);
    }

    pub fn finish_index_batch(&mut self) -> Result<()> {
        ensure!(self.index_batch_depth > 0, "index batch is not active");
        self.index_batch_depth -= 1;
        if self.index_batch_depth == 0 {
            self.flush_index_updates()?;
        }
        Ok(())
    }

    pub(crate) fn flush_index_updates(&mut self) -> Result<()> {
        let dirty = std::mem::take(&mut self.dirty_indexes);
        for key in dirty {
            let Some(set) = self.index_cache.remove(&key) else {
                continue;
            };
            // See `mark_index_dirty`: serialize sorted references (identical
            // BCS bytes to the equivalent sorted Vec) instead of cloning ids.
            let result = Self::serialize_index_set(&set).map(|bytes| {
                std::sync::Arc::make_mut(&mut self.overlay).insert(key.clone(), Some(bytes));
            });
            self.index_cache.insert(key, set);
            result?;
        }
        Ok(())
    }

    pub(crate) fn add_to_index_list(&mut self, key: &[u8], value: String) -> Result<()> {
        let changed = self.load_index_set_cached(key)?.insert(value);
        if changed {
            self.mark_index_dirty(key)?;
        }
        Ok(())
    }

    pub(crate) fn remove_from_index_list(&mut self, key: &[u8], value: &str) -> Result<()> {
        let changed = self.load_index_set_cached(key)?.remove(value);
        if changed {
            self.mark_index_dirty(key)?;
        }
        Ok(())
    }

    /// Retrieves all Collection IDs from the index
    pub fn try_get_all_collection_ids(&self) -> Result<Vec<String>> {
        self.load_index_list(b"nft_collection_index")
    }

    /// Retrieve all collection IDs from the index.
    #[must_use]
    pub fn get_all_collection_ids(&self) -> Vec<String> {
        self.try_get_all_collection_ids()
            .unwrap_or_else(|error| Self::log_index_read_error("nft_collection_index", error))
    }

    /// Retrieves NFT IDs for the specified collection from the index
    pub fn try_get_collection_nft_ids(&self, collection_id: &str) -> Result<Vec<String>> {
        self.load_index_list(&collection_members_key(collection_id))
    }

    /// Retrieve NFT IDs for the specified collection.
    #[must_use]
    pub fn get_collection_nft_ids(&self, collection_id: &str) -> Vec<String> {
        self.try_get_collection_nft_ids(collection_id).unwrap_or_else(|error| {
            Self::log_index_read_error(&format!("collection_members:{collection_id}"), error)
        })
    }

    fn is_object_derived_index_key(key: &[u8]) -> bool {
        key == b"object_index"
            || key == OWNER_INDEX_KEY
            || key == PACKAGE_INDEX_KEY
            || key.starts_with(b"owned_objects:")
            || key.starts_with(b"owned_by_object:")
    }

    /// Live object set from the persistent store, with overlay writes and
    /// deletions applied.
    fn collect_live_objects(&self) -> Result<BTreeMap<String, StoredObject>> {
        let mut objects: BTreeMap<String, StoredObject> = BTreeMap::new();
        for (key, value) in self
            .store
            .logical_entries()
            .context("Failed to read state entries while rebuilding object indexes")?
        {
            let Some(raw_id) = key.strip_prefix(b"object:") else {
                continue;
            };
            let id = std::str::from_utf8(raw_id)
                .context("Canonical object key contains a non-UTF-8 id")?;
            let Some(canonical) = canonical_object_id(id) else {
                continue;
            };
            let object: StoredObject =
                bcs::from_bytes(&value).with_context(|| format!("Malformed object record {id}"))?;
            objects.insert(canonical, object);
        }
        for (key, value) in self.overlay.iter() {
            let Some(raw_id) = key.strip_prefix(b"object:") else {
                continue;
            };
            let Ok(id) = std::str::from_utf8(raw_id) else {
                continue;
            };
            let Some(canonical) = canonical_object_id(id) else {
                continue;
            };
            match value {
                Some(bytes) => {
                    let object: StoredObject = bcs::from_bytes(bytes)
                        .with_context(|| format!("Malformed object record {id}"))?;
                    objects.insert(canonical, object);
                }
                None => {
                    objects.remove(&canonical);
                }
            }
        }
        Ok(objects)
    }

    /// Complete object-derived index contents computed from live objects only.
    fn expected_object_indexes(&self) -> Result<BTreeMap<Vec<u8>, BTreeSet<String>>> {
        let mut indexes: BTreeMap<Vec<u8>, BTreeSet<String>> = BTreeMap::new();
        indexes.insert(b"object_index".to_vec(), BTreeSet::new());
        indexes.insert(OWNER_INDEX_KEY.to_vec(), BTreeSet::new());
        indexes.insert(PACKAGE_INDEX_KEY.to_vec(), BTreeSet::new());

        for (id, object) in self.collect_live_objects()? {
            indexes.entry(b"object_index".to_vec()).or_default().insert(id.clone());
            if let Some(key) = owned_index_key(&object.owner, &object.owner_kind) {
                indexes.entry(key).or_default().insert(id.clone());
            }
            if matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                indexes
                    .entry(OWNER_INDEX_KEY.to_vec())
                    .or_default()
                    .insert(object.owner.to_hex_literal());
            }
            if kanari_types::package::PackageModule::is_package_type(&object.type_name) {
                indexes.entry(PACKAGE_INDEX_KEY.to_vec()).or_default().insert(id);
            }
        }
        Ok(indexes)
    }

    /// Recompute every object-derived index from canonical objects.
    ///
    /// Objects are authority; this makes that explicit and gives operators a
    /// repair path for a crashed or partially migrated index. Collection
    /// indexes (`nft_collection_index`, `collection_members:*`) are event-derived
    /// and are intentionally left untouched.
    pub fn rebuild_indexes_from_objects(&mut self) -> Result<()> {
        let expected = self.expected_object_indexes()?;

        // Drop every existing object-derived index key (store + overlay) so
        // memberships that no longer exist cannot linger.
        let mut stale_keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (key, _) in
            self.store.logical_entries().context("Failed to read existing indexes for rebuild")?
        {
            if Self::is_object_derived_index_key(&key) {
                stale_keys.insert(key);
            }
        }
        let overlay_keys = self.overlay.keys().cloned().collect::<Vec<_>>();
        for key in overlay_keys {
            if Self::is_object_derived_index_key(&key) {
                stale_keys.insert(key);
            }
        }
        for key in stale_keys {
            std::sync::Arc::make_mut(&mut self.overlay).insert(key, None);
        }

        for (key, ids) in expected {
            let values = ids.into_iter().collect::<Vec<_>>();
            self.save_internal(&key, &values)?;
        }
        self.index_cache.clear();
        self.dirty_indexes.clear();
        Ok(())
    }

    /// Check that every object-derived index matches the live object set.
    ///
    /// Returns an error naming the first missing/unexpected membership so a
    /// failed audit is actionable. Intended for startup and post-apply checks.
    pub fn verify_indexes(&self) -> Result<()> {
        let expected = self.expected_object_indexes()?;

        let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (key, _) in self
            .store
            .logical_entries()
            .context("Failed to read existing indexes for verification")?
        {
            if Self::is_object_derived_index_key(&key) {
                keys.insert(key);
            }
        }
        for key in self.overlay.keys().cloned() {
            if Self::is_object_derived_index_key(&key) {
                keys.insert(key);
            }
        }
        keys.extend(expected.keys().cloned());

        for key in keys {
            let current: BTreeSet<String> = self.load_index_list(&key)?.into_iter().collect();
            let expected_set = expected.get(&key).cloned().unwrap_or_default();
            if current == expected_set {
                continue;
            }
            let missing = expected_set.difference(&current).cloned().collect::<Vec<_>>();
            let unexpected = current.difference(&expected_set).cloned().collect::<Vec<_>>();
            anyhow::bail!(
                "Index {} is inconsistent with live objects: missing {:?}, unexpected {:?}",
                String::from_utf8_lossy(&key),
                missing,
                unexpected
            );
        }
        Ok(())
    }

    pub(crate) fn log_index_read_error(index_name: &str, error: anyhow::Error) -> Vec<String> {
        log::error!("[StateManager] Failed to load index {index_name}: {error:#}");
        Vec::new()
    }
}
