// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Derived index lists (owners, owned objects, collections).
//!
//! Object-derived indexes (`object_index`, owner/owned lists, package,
//! module and collection indexes) are memory-resident only: they are
//! never flushed to the persistent store and are recomputed from live
//! canonical objects on demand (`expected_object_indexes`). Collection
//! membership derives from the `collection` address embedded in each
//! KRC-721 `Nft` object (the same value `MintLog` events carried), so no
//! event replay or persisted membership list is needed.

use super::{
    BTreeMap, BTreeSet, Context, MODULE_INDEX_KEY, NFT_COLLECTION_INDEX_KEY, OBJECT_INDEX_KEY,
    OWNER_INDEX_KEY, ObjectOwnerKind, PACKAGE_INDEX_KEY, Result, StateManager, StoredObject,
    collection_members_key, ensure, owned_index_key,
};
use crate::common::keys::{
    COLLECTION_MEMBERS_PREFIX, OWNED_BY_OBJECT_PREFIX, OWNED_OBJECTS_PREFIX,
};
use kanari_types::collection::CollectionModule;
use kanari_types::krc_721::Krc721Module;
use kanari_types::layout::MOVE_UID_BYTES;
use move_core_types::account_address::AccountAddress;
use rayon::prelude::*;

impl StateManager {
    /// Remove `object_index` entries that no longer have a backing object record.
    /// This keeps index/object invariants consistent when external persistence
    /// paths (runtime object storage) updated objects directly.
    pub(crate) fn prune_stale_object_index(&mut self) -> Result<()> {
        let ids = self.load_index_list(OBJECT_INDEX_KEY)?;
        if ids.is_empty() {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(ids.len());
        let mut changed = false;
        for id in ids {
            let canonical = Self::canonical_owned_object_id(&id)?;
            let exists = self.read_stored_object(&canonical)?.is_some();
            if exists {
                kept.push(canonical);
            } else {
                changed = true;
            }
        }
        if changed {
            self.save_internal(OBJECT_INDEX_KEY, &kept)?;
        }
        Ok(())
    }

    /// Collection membership has no incremental maintenance path (it derives
    /// purely from live objects at read time), so a cached snapshot taken
    /// before a later publish/mint would go permanently stale. Collection
    /// keys are therefore never served from (or populated into) the cache.
    fn is_collection_index_key(key: &[u8]) -> bool {
        key == NFT_COLLECTION_INDEX_KEY || key.starts_with(COLLECTION_MEMBERS_PREFIX)
    }

    pub(crate) fn load_index_list(&self, key: &[u8]) -> Result<Vec<String>> {
        if !Self::is_collection_index_key(key)
            && let Some(cached) = self.index_cache.get(key)
        {
            // Cache sets are unordered hash sets; preserve the sorted-list
            // contract at this boundary.
            let mut ids: Vec<String> = cached.iter().cloned().collect();
            ids.sort_unstable();
            return Ok(ids);
        }
        if Self::is_object_derived_index_key(key) {
            // Derived indexes have no persisted authority: recompute from
            // live canonical objects instead of reading any stored list.
            let expected = self.expected_object_indexes()?;
            return Ok(expected.get(key).cloned().unwrap_or_default().into_iter().collect());
        }
        Ok(self.load_internal(key)?.unwrap_or_default())
    }

    /// Current in-memory/overlay contents of an index without triggering
    /// a rebuild â€” used by `verify_indexes` to audit actual state.
    fn load_index_list_raw(&self, key: &[u8]) -> Result<Vec<String>> {
        if let Some(cached) = self.index_cache.get(key) {
            let mut ids: Vec<String> = cached.iter().cloned().collect();
            ids.sort_unstable();
            return Ok(ids);
        }
        match self.overlay.get(key) {
            Some(Some(bytes)) => Ok(bcs::from_bytes(bytes)?),
            Some(None) => Ok(Vec::new()),
            None => Ok(self.load_internal(key)?.unwrap_or_default()),
        }
    }

    /// Serialize a cached index set with deterministic (sorted) BCS bytes,
    /// identical to the previous BTreeSet-backed encoding.
    fn serialize_index_set(set: &ahash::AHashSet<String>) -> Result<Vec<u8>> {
        let mut ids: Vec<&String> = set.iter().collect();
        ids.sort_unstable();
        // Manual BCS encoding of Vec<String> (uleb128 count, then uleb128
        // length + utf8 bytes per item) produces byte-identical output to
        // bcs::to_bytes(&ids) without the generic serializer's per-item
        // dispatch; index lists are flushed on every batch apply.
        let capacity = set.iter().fold(10usize, |total, id| total.saturating_add(id.len() + 10));
        let mut out = Vec::with_capacity(capacity);
        kanari_types::bcs_codec::write_uleb128(&mut out, ids.len() as u64);
        for id in ids {
            kanari_types::bcs_codec::write_uleb128(&mut out, id.len() as u64);
            out.extend_from_slice(id.as_bytes());
        }
        Ok(out)
    }

    /// Read an index as a set through the write buffer. Index mutators use this
    /// so repeated additions in one batch do not rebuild the whole list per tx.
    pub(crate) fn load_index_set_cached(
        &mut self,
        key: &[u8],
    ) -> Result<&mut ahash::AHashSet<String>> {
        if !self.index_cache.contains_key(key) {
            if Self::is_object_derived_index_key(key) {
                // Populate every derived index from live objects in one
                // scan; the persistent store is never consulted for these.
                let expected = self.expected_object_indexes()?;
                let cache = std::sync::Arc::make_mut(&mut self.index_cache);
                for (expected_key, set) in expected {
                    // Never snapshot collection keys into the cache from a
                    // populate-all scan: they have no maintenance path, so
                    // the snapshot would freeze at scan time (see
                    // `is_collection_index_key`).
                    if expected_key != key && Self::is_collection_index_key(&expected_key) {
                        continue;
                    }
                    cache.entry(expected_key).or_insert_with(|| set.into_iter().collect());
                }
                // The requested key may legitimately be absent from the
                // expected map (e.g. an owner with no objects yet).
                cache.entry(key.to_vec()).or_default();
            } else {
                let ids: Vec<String> = self.load_internal(key)?.unwrap_or_default();
                std::sync::Arc::make_mut(&mut self.index_cache)
                    .insert(key.to_vec(), ids.into_iter().collect());
            }
        }
        Ok(std::sync::Arc::make_mut(&mut self.index_cache)
            .get_mut(key)
            .expect("index cache entry was just ensured"))
    }

    /// Persist the cached set immediately, or mark it for one flush at the end
    /// of the current index batch.
    pub(crate) fn mark_index_dirty(&mut self, key: &[u8]) -> Result<()> {
        if self.index_batch_depth == 0 {
            self.dirty_indexes.remove(key);
            // BCS encodes a set and a vec identically (length + elements in
            // iteration order), so serialize the cached set in place instead
            // of cloning every id into a temporary Vec first.
            let removed = self
                .index_cache
                .contains_key(key)
                .then(|| std::sync::Arc::make_mut(&mut self.index_cache).remove(key))
                .flatten();
            match removed {
                Some(set) => {
                    let result = Self::serialize_index_set(&set).map(|bytes| {
                        std::sync::Arc::make_mut(&mut self.overlay)
                            .insert(key.to_vec(), Some(bytes));
                    });
                    std::sync::Arc::make_mut(&mut self.index_cache).insert(key.to_vec(), set);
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
        // Take the dirty sets out, serialize them in parallel (sorting and
        // encoding each list is independent), then write the overlay entries
        // and restore the cache serially in the original key order. The
        // produced bytes are identical to the previous serial flush.
        let mut taken: Vec<(Vec<u8>, ahash::AHashSet<String>)> = Vec::with_capacity(dirty.len());
        for key in dirty {
            let set = self
                .index_cache
                .contains_key(&key)
                .then(|| std::sync::Arc::make_mut(&mut self.index_cache).remove(&key))
                .flatten();
            if let Some(set) = set {
                taken.push((key, set));
            }
        }
        let serialized: Vec<Vec<u8>> = {
            use rayon::prelude::*;
            taken
                .par_iter()
                .map(|(_, set)| Self::serialize_index_set(set))
                .collect::<Result<Vec<_>>>()?
        };
        for ((key, set), bytes) in taken.into_iter().zip(serialized) {
            std::sync::Arc::make_mut(&mut self.overlay).insert(key.clone(), Some(bytes));
            std::sync::Arc::make_mut(&mut self.index_cache).insert(key, set);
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

    /// Retrieves all Collection IDs from the derived index.
    pub fn try_get_all_collection_ids(&self) -> Result<Vec<String>> {
        self.load_index_list(NFT_COLLECTION_INDEX_KEY)
    }

    /// Retrieves NFT IDs for the specified collection from the derived index.
    pub fn try_get_collection_nft_ids(&self, collection_id: &str) -> Result<Vec<String>> {
        self.load_index_list(&collection_members_key(collection_id))
    }

    pub(crate) fn is_object_derived_index_key(key: &[u8]) -> bool {
        key == OBJECT_INDEX_KEY
            || key == OWNER_INDEX_KEY
            || key == PACKAGE_INDEX_KEY
            || key == MODULE_INDEX_KEY
            || key.starts_with(OWNED_OBJECTS_PREFIX)
            || key.starts_with(OWNED_BY_OBJECT_PREFIX)
            || key == NFT_COLLECTION_INDEX_KEY
            || key.starts_with(COLLECTION_MEMBERS_PREFIX)
    }

    /// Live object set from the persistent store, with overlay writes and
    /// deletions applied. Delegates to the shared storage enumeration so
    /// every derived view walks exactly the same object set.
    fn collect_live_objects(&self) -> Result<BTreeMap<String, StoredObject>> {
        let view: crate::StateViewRef =
            std::sync::Arc::new(crate::OverlayStateView::new(self.overlay.clone()));
        crate::storage::state_view::live_objects(&self.store, Some(&view))
            .context("Failed to read state entries while rebuilding object indexes")
    }

    /// Complete object-derived index contents computed from live objects only.
    pub(crate) fn expected_object_indexes(&self) -> Result<BTreeMap<Vec<u8>, BTreeSet<String>>> {
        let mut indexes: BTreeMap<Vec<u8>, BTreeSet<String>> = BTreeMap::new();
        indexes.insert(OBJECT_INDEX_KEY.to_vec(), BTreeSet::new());
        indexes.insert(OWNER_INDEX_KEY.to_vec(), BTreeSet::new());
        indexes.insert(PACKAGE_INDEX_KEY.to_vec(), BTreeSet::new());
        indexes.insert(NFT_COLLECTION_INDEX_KEY.to_vec(), BTreeSet::new());
        indexes.insert(MODULE_INDEX_KEY.to_vec(), BTreeSet::new());

        // Per-object membership derivations are independent, so compute
        // them in parallel and merge serially into the index sets. Error
        // semantics are unchanged (malformed Package/Nft payloads fail
        // closed). `module_index` derives from Package objects (publisher
        // + module names), exactly like the state-root keep-set: stray
        // `module:` writes without a Package object never enter either
        // derived view.
        let objects = self.collect_live_objects()?;
        let contributions: Vec<Vec<(Vec<u8>, String)>> = objects
            .par_iter()
            .map(|(id, object)| -> Result<Vec<(Vec<u8>, String)>> {
                let mut out = Vec::with_capacity(4);
                out.push((OBJECT_INDEX_KEY.to_vec(), id.clone()));
                if let Some(key) = owned_index_key(&object.owner, &object.owner_kind) {
                    out.push((key, id.clone()));
                }
                if matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_)) {
                    out.push((OWNER_INDEX_KEY.to_vec(), object.owner.to_hex_literal()));
                }
                if kanari_types::package::PackageModule::is_package_type(&object.type_name) {
                    out.push((PACKAGE_INDEX_KEY.to_vec(), id.clone()));
                    let package = bcs::from_bytes::<kanari_types::package::Package>(&object.data)
                        .with_context(|| format!("Malformed Package object {id}"))?;
                    for name in &package.modules {
                        out.push((
                            MODULE_INDEX_KEY.to_vec(),
                            crate::common::keys::module_key(&package.publisher, name),
                        ));
                    }
                }
                if CollectionModule::is_collection_type(&object.type_name) {
                    out.push((NFT_COLLECTION_INDEX_KEY.to_vec(), id.clone()));
                }
                if Krc721Module::is_nft_object_type(&object.type_name) {
                    // `Nft` BCS layout: UID (32 bytes) followed by the embedded
                    // `collection` address — the same value `MintLog` carried,
                    // so membership derives from the object itself. Standalone
                    // mints use the zero address and were never event-indexed.
                    // A truncated payload is corruption, not absence: fail
                    // closed like every other canonical decode on this path.
                    ensure!(
                        object.data.len() >= MOVE_UID_BYTES + AccountAddress::LENGTH,
                        "Malformed KRC-721 Nft object {id}: truncated payload"
                    );
                    let coll_bytes: [u8; AccountAddress::LENGTH] = object.data
                        [MOVE_UID_BYTES..MOVE_UID_BYTES + AccountAddress::LENGTH]
                        .try_into()
                        .expect("length checked");
                    if coll_bytes.iter().any(|b| *b != 0) {
                        let coll_addr =
                            move_core_types::account_address::AccountAddress::from_bytes(
                                coll_bytes,
                            )
                            .with_context(|| {
                                format!(
                                    "Malformed KRC-721 Nft object {id}: invalid collection address"
                                )
                            })?;
                        let coll_key = collection_members_key(
                            &crate::common::ids::object_id_for_address(&coll_addr),
                        );
                        out.push((coll_key, id.clone()));
                    }
                }
                Ok(out)
            })
            .collect::<Result<Vec<_>>>()?;
        for contribution in contributions {
            for (key, member) in contribution {
                indexes.entry(key).or_default().insert(member);
            }
        }
        Ok(indexes)
    }

    /// Recompute every object-derived index from canonical objects.
    ///
    /// Objects are authority; this makes that explicit and gives operators a
    /// repair path for a crashed or partially migrated index. Stale
    /// persisted index keys from older schemas are dropped in the sweep.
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
        std::sync::Arc::make_mut(&mut self.index_cache).clear();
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
            let current: BTreeSet<String> = self.load_index_list_raw(&key)?.into_iter().collect();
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
}
