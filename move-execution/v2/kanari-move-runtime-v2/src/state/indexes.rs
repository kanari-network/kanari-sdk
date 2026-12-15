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
    collection_members_key, ensure, object_owned_objects_key, owned_objects_key,
};
use crate::common::keys::{
    COLLECTION_MEMBERS_PREFIX, OWNED_BY_OBJECT_PREFIX, OWNED_OBJECTS_PREFIX,
};
use kanari_types::collection::CollectionModule;
use kanari_types::krc_721::Krc721Module;
use kanari_types::layout::MOVE_UID_BYTES;
use move_core_types::account_address::AccountAddress;
use rayon::prelude::*;

/// Decode one `object:` entry into `(canonical_id, value)` where a `None`
/// value is an overlay tombstone. Store entries pass `strict_utf8 = true`
/// (non-UTF-8 ids fail closed); overlay entries skip them, matching
/// `storage::state_view::live_objects`.
fn decode_live_object_entry(
    key: &[u8],
    value: Option<&[u8]>,
    strict_utf8: bool,
) -> Result<Option<(String, Option<StoredObject>)>> {
    let Some(raw_id) = key.strip_prefix(b"object:") else {
        return Ok(None);
    };
    let raw_id = match (std::str::from_utf8(raw_id), strict_utf8) {
        (Ok(raw_id), _) => raw_id,
        (Err(error), true) => {
            return Err(error).context("Canonical object key contains a non-UTF-8 id");
        }
        (Err(_), false) => return Ok(None),
    };
    let Some(id) = kanari_types::object::canonical_object_id(raw_id) else {
        return Ok(None);
    };
    let object = match value {
        Some(bytes) => {
            Some(bcs::from_bytes(bytes).with_context(|| format!("Malformed object record {id}"))?)
        }
        None => None,
    };
    Ok(Some((id, object)))
}

/// Owner addresses named by `prefix || owner[32]` keys in `wanted`.
fn wanted_owner_addresses(
    wanted: &ahash::AHashSet<Vec<u8>>,
    prefix: &[u8],
) -> ahash::AHashSet<AccountAddress> {
    wanted
        .iter()
        .filter_map(|key| key.strip_prefix(prefix))
        .filter_map(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .filter_map(|bytes| AccountAddress::from_bytes(bytes).ok())
        .collect()
}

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
            let wanted: ahash::AHashSet<Vec<u8>> = [key.to_vec()].into_iter().collect();
            let expected = self.expected_object_indexes_for_keys(Some(&wanted))?;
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
                let expected = self.expected_object_indexes_for_keys(None)?;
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

    /// Live objects from the persistent store, with overlay writes and
    /// deletions applied, as a vector sorted by canonical id.
    ///
    /// Semantics match `storage::state_view::live_objects` exactly (same
    /// skip/error rules, last write per canonical id wins), but decoding is
    /// parallel and the overlay merge is a linear two-pointer pass instead
    /// of cloning the whole overlay and re-inserting every object into a
    /// `BTreeMap` serially; both dominated index rebuilds on large states.
    pub(crate) fn collect_live_objects_vec(&self) -> Result<Vec<(String, StoredObject)>> {
        let store_entries =
            self.store.logical_entries_filtered(|key| key.starts_with(b"object:"))?;
        let decoded_store: Vec<Option<(String, Option<StoredObject>)>> = store_entries
            .par_iter()
            .map(|(key, value)| decode_live_object_entry(key, Some(value), true))
            .collect::<Result<Vec<_>>>()?;
        let store_objects = Self::sort_unique_by_object_id(
            decoded_store
                .into_iter()
                .flatten()
                .filter_map(|(id, object)| object.map(|object| (id, object)))
                .collect::<Vec<_>>(),
        );

        let overlay_refs: Vec<(&Vec<u8>, &Option<Vec<u8>>)> =
            self.overlay.iter().filter(|(key, _)| key.starts_with(b"object:")).collect();
        let decoded_overlay: Vec<Option<(String, Option<StoredObject>)>> = overlay_refs
            .par_iter()
            .map(|(key, value)| decode_live_object_entry(key, value.as_deref(), false))
            .collect::<Result<Vec<_>>>()?;
        let overlay_objects = Self::sort_unique_by_object_id(
            decoded_overlay.into_iter().flatten().collect::<Vec<_>>(),
        );

        let mut merged = Vec::with_capacity(store_objects.len() + overlay_objects.len());
        let mut store_iter = store_objects.into_iter().peekable();
        let mut overlay_iter = overlay_objects.into_iter().peekable();
        loop {
            match (store_iter.peek(), overlay_iter.peek()) {
                (Some((store_id, _)), Some((overlay_id, _))) => {
                    if overlay_id.as_str() < store_id.as_str() {
                        let (id, object) = overlay_iter.next().expect("peeked overlay entry");
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    } else if store_id.as_str() < overlay_id.as_str() {
                        merged.push(store_iter.next().expect("peeked store entry"));
                    } else {
                        store_iter.next();
                        let (id, object) = overlay_iter.next().expect("peeked overlay entry");
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    }
                }
                (Some(_), None) => {
                    merged.extend(store_iter);
                    break;
                }
                (None, Some(_)) => {
                    for (id, object) in overlay_iter {
                        if let Some(object) = object {
                            merged.push((id, object));
                        }
                    }
                    break;
                }
                (None, None) => break,
            }
        }
        Ok(merged)
    }

    /// Stable-sort by canonical id and keep the last entry per id, matching
    /// sequential `BTreeMap` insertion order for duplicate canonical ids.
    fn sort_unique_by_object_id<T: Send + Sync>(mut entries: Vec<(String, T)>) -> Vec<(String, T)> {
        entries.par_sort_by(|left, right| left.0.cmp(&right.0));
        entries.reverse();
        entries.dedup_by(|left, right| left.0 == right.0);
        entries.reverse();
        entries
    }

    /// Object-derived index contents computed from live objects only,
    /// restricted to `wanted` keys (`None` means every key). Membership
    /// derivations and fail-closed payload decoding still run for every
    /// live object; only set insertions for unwanted keys are skipped, so
    /// callers that need a handful of keys from a large state do not pay to
    /// materialize (and then discard) every other owner's set.
    pub(crate) fn expected_object_indexes_for_keys(
        &self,
        wanted: Option<&ahash::AHashSet<Vec<u8>>>,
    ) -> Result<BTreeMap<Vec<u8>, BTreeSet<String>>> {
        let wanted_key = |key: &[u8]| wanted.is_none_or(|set| set.contains(key));
        let mut indexes: BTreeMap<Vec<u8>, BTreeSet<String>> = BTreeMap::new();
        for global_key in [
            OBJECT_INDEX_KEY,
            OWNER_INDEX_KEY,
            PACKAGE_INDEX_KEY,
            NFT_COLLECTION_INDEX_KEY,
            MODULE_INDEX_KEY,
        ] {
            if wanted_key(global_key) {
                indexes.insert(global_key.to_vec(), BTreeSet::new());
            }
        }

        // Per-object membership derivations are independent, so compute
        // them in parallel and merge serially into the index sets. Error
        // semantics are unchanged (malformed Package/Nft payloads fail
        // closed). `module_index` derives from Package objects (publisher
        // + module names), exactly like the state-root keep-set: stray
        // `module:` writes without a Package object never enter either
        // derived view.
        // Owner membership is tested against the owner address directly so
        // the per-object scan does not allocate (and hash) the owned-objects
        // key for objects whose owner was not requested.
        let wanted_owners = wanted.map(|set| wanted_owner_addresses(set, OWNED_OBJECTS_PREFIX));
        let wanted_object_owners =
            wanted.map(|set| wanted_owner_addresses(set, OWNED_BY_OBJECT_PREFIX));
        let objects = self
            .collect_live_objects_vec()
            .context("Failed to read state entries while rebuilding object indexes")?;
        let contributions: Vec<Vec<(Vec<u8>, String)>> = objects
            .par_iter()
            .map(|(id, object)| -> Result<Vec<(Vec<u8>, String)>> {
                let mut out = Vec::with_capacity(4);
                if wanted_key(OBJECT_INDEX_KEY) {
                    out.push((OBJECT_INDEX_KEY.to_vec(), id.clone()));
                }
                match object.owner_kind {
                    ObjectOwnerKind::AddressOwner(_) | ObjectOwnerKind::Immutable => {
                        if wanted_owners
                            .as_ref()
                            .is_none_or(|owners| owners.contains(&object.owner))
                        {
                            out.push((owned_objects_key(&object.owner), id.clone()));
                        }
                    }
                    ObjectOwnerKind::ObjectOwner(_) => {
                        if wanted_object_owners
                            .as_ref()
                            .is_none_or(|owners| owners.contains(&object.owner))
                        {
                            out.push((object_owned_objects_key(&object.owner), id.clone()));
                        }
                    }
                    ObjectOwnerKind::Shared { .. } => {}
                }
                if matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    && wanted_key(OWNER_INDEX_KEY)
                {
                    out.push((OWNER_INDEX_KEY.to_vec(), object.owner.to_hex_literal()));
                }
                if kanari_types::package::PackageModule::is_package_type(&object.type_name) {
                    if wanted_key(PACKAGE_INDEX_KEY) {
                        out.push((PACKAGE_INDEX_KEY.to_vec(), id.clone()));
                    }
                    let package = bcs::from_bytes::<kanari_types::package::Package>(&object.data)
                        .with_context(|| format!("Malformed Package object {id}"))?;
                    if wanted_key(MODULE_INDEX_KEY) {
                        for name in &package.modules {
                            out.push((
                                MODULE_INDEX_KEY.to_vec(),
                                crate::common::keys::module_key(&package.publisher, name),
                            ));
                        }
                    }
                }
                if CollectionModule::is_collection_type(&object.type_name)
                    && wanted_key(NFT_COLLECTION_INDEX_KEY)
                {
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
                        if wanted_key(&coll_key) {
                            out.push((coll_key, id.clone()));
                        }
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
        let expected = self.expected_object_indexes_for_keys(None)?;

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
        let expected = self.expected_object_indexes_for_keys(None)?;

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
