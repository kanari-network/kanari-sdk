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

mod collect;
mod expected;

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
            let refs = self.index_refs_for_members(OBJECT_INDEX_KEY, kept.iter(), true)?;
            self.save_internal(OBJECT_INDEX_KEY, &refs)?;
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
        Ok(self.load_index_ref_list(key)?.into_iter().map(|(id, _)| id).collect())
    }

    /// Whether members of `key` are object ids (version = latest object
    /// version) as opposed to derived non-object members (owner addresses in
    /// `owner_index`, `module:...` strings in `module_index`), whose version
    /// field is meaningless and encoded as 0.
    fn index_members_are_object_refs(key: &[u8]) -> bool {
        key != OWNER_INDEX_KEY && key != MODULE_INDEX_KEY
    }

    /// Resolve sorted, deduplicated `(member, version)` refs for an index.
    /// In strict mode object members fail closed when a member has no live
    /// object; the index flush path is lenient (version 0) because derived
    /// cache entries may transiently precede their object record — derived
    /// indexes are rebuilt from live objects, never trusted from the cache.
    fn index_refs_for_members<'a>(
        &self,
        key: &[u8],
        members: impl Iterator<Item = &'a String>,
        strict: bool,
    ) -> Result<Vec<(String, u64)>> {
        let mut ids: Vec<String> = members.cloned().collect();
        ids.sort_unstable();
        ids.dedup();
        let mut refs = Vec::with_capacity(ids.len());
        for id in ids {
            let version = if Self::index_members_are_object_refs(key) {
                match self.read_latest_object_version(&id)? {
                    Some(version) => version,
                    None if strict => {
                        anyhow::bail!(
                            "Index {} references missing object {id}",
                            String::from_utf8_lossy(key)
                        )
                    }
                    None => 0,
                }
            } else {
                0
            };
            refs.push((id, version));
        }
        Ok(refs)
    }

    /// Raw durable index bytes from overlay/store (no typed re-decode).
    fn index_raw_bytes(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.overlay.get(key) {
            Some(Some(bytes)) => Ok(Some(bytes.clone())),
            Some(None) => Ok(None),
            None => Ok(self.store.load_raw(key)?),
        }
    }

    /// Read an index as versioned refs `(id, version)`.
    ///
    /// Object-derived indexes resolve from the live object set (cache or
    /// recompute), so versions are the current latest versions. Other index
    /// keys decode strictly from durable `Vec<(id, version)>` bytes.
    pub fn load_index_ref_list(&self, key: &[u8]) -> Result<Vec<(String, u64)>> {
        if Self::is_object_derived_index_key(key) {
            if !Self::is_collection_index_key(key)
                && let Some(cached) = self.index_cache.get(key)
            {
                // Module members are not object ids: resolve their Package
                // object version (mirrors the flush serializer). Owner-address
                // members and other non-object refs stay version 0.
                if key == MODULE_INDEX_KEY {
                    let module_versions = self.module_index_versions()?;
                    let mut refs: Vec<(String, u64)> = cached
                        .iter()
                        .map(|member| {
                            (member.clone(), module_versions.get(member).copied().unwrap_or(0))
                        })
                        .collect();
                    refs.sort_unstable();
                    return Ok(refs);
                }
                return self.index_refs_for_members(key, cached.iter(), false);
            }
            let wanted: ahash::AHashSet<Vec<u8>> = [key.to_vec()].into_iter().collect();
            let expected = self.expected_object_ref_indexes_for_keys(Some(&wanted))?;
            return Ok(expected
                .get(key)
                .map(|members| members.iter().map(|(id, v)| (id.clone(), *v)).collect())
                .unwrap_or_default());
        }
        let Some(bytes) = self.index_raw_bytes(key)? else {
            return Ok(Vec::new());
        };
        Ok(bcs::from_bytes::<Vec<(String, u64)>>(&bytes)?)
    }

    /// Current in-memory/overlay contents of an index without triggering a
    /// rebuild — used by `verify_indexes` to audit actual state.
    fn load_index_list_raw(&self, key: &[u8]) -> Result<Vec<String>> {
        if let Some(cached) = self.index_cache.get(key) {
            let mut ids: Vec<String> = cached.iter().cloned().collect();
            ids.sort_unstable();
            return Ok(ids);
        }
        let Some(bytes) = self.index_raw_bytes(key)? else {
            return Ok(Vec::new());
        };
        // Strict single durable format: Vec<(member, version)>.
        let mut ids = bcs::from_bytes::<Vec<(String, u64)>>(&bytes)?
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        Ok(ids)
    }

    /// `module:` member → Package object version, from live Package objects.
    fn module_index_versions(&self) -> Result<BTreeMap<String, u64>> {
        use kanari_types::package::{Package, PackageModule};
        let mut versions = BTreeMap::new();
        for (_, object) in self.collect_live_objects_vec()? {
            if PackageModule::is_package_type(&object.type_name) {
                let package = bcs::from_bytes::<Package>(&object.data)
                    .with_context(|| format!("Malformed Package object {}", object.id))?;
                for name in &package.modules {
                    let member = crate::common::keys::module_key(&package.publisher, name);
                    versions.insert(member, object.version);
                }
            }
        }
        Ok(versions)
    }

    /// Serialize an index set in the single durable format
    /// `Vec<(member, version)>` (sorted by member): object members carry
    /// their latest object version (0 while only cached); module members
    /// carry their Package version from `module_versions`; owner members
    /// are addresses, not object refs, and carry version 0.
    fn serialize_index_set(
        &self,
        key: &[u8],
        set: &ahash::AHashSet<String>,
        module_versions: &BTreeMap<String, u64>,
    ) -> Result<Vec<u8>> {
        let refs = if key == MODULE_INDEX_KEY {
            let mut refs: Vec<(String, u64)> = set
                .iter()
                .map(|member| (member.clone(), module_versions.get(member).copied().unwrap_or(0)))
                .collect();
            refs.sort_unstable();
            refs
        } else {
            self.index_refs_for_members(key, set.iter(), false)?
        };
        bcs::to_bytes(&refs).context("serialize versioned index refs")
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
                let refs = self.load_index_ref_list(key)?;
                std::sync::Arc::make_mut(&mut self.index_cache)
                    .insert(key.to_vec(), refs.into_iter().map(|(id, _)| id).collect());
            }
        }
        std::sync::Arc::make_mut(&mut self.index_cache)
            .get_mut(key)
            .ok_or_else(|| anyhow::anyhow!("index cache entry missing after initialization"))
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
                    let result =
                        self.serialize_index_set(key, &set, &BTreeMap::new()).map(|bytes| {
                            std::sync::Arc::make_mut(&mut self.overlay)
                                .insert(key.to_vec(), Some(bytes));
                        });
                    std::sync::Arc::make_mut(&mut self.index_cache).insert(key.to_vec(), set);
                    result?;
                }
                None => {
                    self.save_internal_without_index_invalidation(
                        key,
                        &Vec::<(String, u64)>::new(),
                    )?;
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
        // Resolve Package versions once for a dirty module index (publish
        // paths only); other keys ignore the map.
        let module_versions = if taken.iter().any(|(key, _)| key == MODULE_INDEX_KEY) {
            self.module_index_versions()?
        } else {
            BTreeMap::new()
        };
        let serialized: Vec<Vec<u8>> = {
            use rayon::prelude::*;
            taken
                .par_iter()
                .map(|(key, set)| self.serialize_index_set(key, set, &module_versions))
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
    /// Recompute every object-derived index from canonical objects.
    ///
    /// Objects are authority; this makes that explicit and gives operators a
    /// repair path for a crashed or partially migrated index. Stale
    /// persisted index keys from older schemas are dropped in the sweep.
    pub fn rebuild_indexes_from_objects(&mut self) -> Result<()> {
        let expected = self.expected_object_ref_indexes_for_keys(None)?;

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

        for (key, members) in expected {
            let refs: Vec<(String, u64)> = members.into_iter().collect();
            self.save_internal(&key, &refs)?;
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
        // Versioned-ref expectation is authoritative; derive the member-set
        // view from it for the membership audit.
        let expected_refs = self.expected_object_ref_indexes_for_keys(None)?;
        let expected: BTreeMap<Vec<u8>, BTreeSet<String>> = expected_refs
            .iter()
            .map(|(key, members)| (key.clone(), members.keys().cloned().collect()))
            .collect();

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
            if current != expected_set {
                let missing = expected_set.difference(&current).cloned().collect::<Vec<_>>();
                let unexpected = current.difference(&expected_set).cloned().collect::<Vec<_>>();
                anyhow::bail!(
                    "Index {} is inconsistent with live objects: missing {:?}, unexpected {:?}",
                    String::from_utf8_lossy(&key),
                    missing,
                    unexpected
                );
            }

            // Version-fidelity audit through the authoritative read API.
            // Object-derived indexes resolve versions from live objects (or
            // recompute), so this checks what consumers actually observe and
            // does not depend on lazily-stale serialized hint bytes: a
            // version-only object mutation leaves index membership unchanged,
            // so the stored ref version is only refreshed on the next
            // membership-changing flush or rebuild, while reads always resolve
            // the current version.
            let actual_versions: BTreeMap<String, u64> =
                self.load_index_ref_list(&key)?.into_iter().collect();
            let expected_versions = expected_refs.get(&key).cloned().unwrap_or_default();
            if actual_versions != expected_versions {
                let version_mismatches = expected_versions
                    .iter()
                    .filter_map(|(member, expected_v)| match actual_versions.get(member) {
                        Some(actual_v) if actual_v != expected_v => {
                            Some(format!("{member}: expected v{expected_v}, found v{actual_v}"))
                        }
                        None => Some(format!("{member}: missing in read refs")),
                        _ => None,
                    })
                    .chain(
                        actual_versions
                            .keys()
                            .filter(|&member| !expected_versions.contains_key(member))
                            .map(|member| format!("{member}: unexpected in read refs")),
                    )
                    .take(20)
                    .collect::<Vec<_>>();
                anyhow::bail!(
                    "Index {} version drift from live objects: {}",
                    String::from_utf8_lossy(&key),
                    version_mismatches.join("; ")
                );
            }
        }
        Ok(())
    }
}
