// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Overlay key-value access and monotonic access versions.

use super::*;

impl StateManager {
    // Helper to write to overlay (pub for genesis module)
    /// Write a serialized value to the overlay buffer.
    pub(crate) fn save_internal<T: Serialize + ?Sized>(
        &mut self,
        key: &[u8],
        value: &T,
    ) -> Result<()> {
        self.save_internal_without_index_invalidation(key, value)?;
        self.invalidate_supply_inventory_cache();
        // A direct write may be to a derived index key. Drop any cached copy so
        // later index reads cannot observe stale membership.
        self.index_cache.remove(key);
        self.dirty_indexes.remove(key);
        Ok(())
    }

    /// Write to the overlay without touching the derived-index cache. Only the
    /// index flush helper should use this, after it has refreshed the cache.
    pub(crate) fn save_internal_without_index_invalidation<T: Serialize + ?Sized>(
        &mut self,
        key: &[u8],
        value: &T,
    ) -> Result<()> {
        let bytes = bcs::to_bytes(value)?;
        std::sync::Arc::make_mut(&mut self.overlay).insert(key.to_vec(), Some(bytes));
        Ok(())
    }

    // Helper to read from overlay then store
    /// Read a value from the overlay or persistent store.
    pub fn load_internal<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        if let Some(val_opt) = self.overlay.get(key) {
            match val_opt {
                Some(bytes) => return Ok(Some(bcs::from_bytes(bytes)?)),
                None => return Ok(None),
            }
        }
        Ok(self.store.load(key)?)
    }

    /// Existence check without deserializing the stored value.
    pub(crate) fn exists_internal(&self, key: &[u8]) -> Result<bool> {
        if let Some(val_opt) = self.overlay.get(key) {
            return Ok(val_opt.is_some());
        }
        self.store.contains(key).map_err(Into::into)
    }

    /// Capture the versions observed by a speculative execution.
    pub fn capture_access_versions(&self, access: &StateAccessSet) -> BTreeMap<Vec<u8>, u64> {
        access
            .reads
            .iter()
            .chain(access.writes.iter())
            .map(|key| (key.clone(), self.access_versions.get(key).copied().unwrap_or(0)))
            .collect()
    }

    /// Get a snapshot of the current access versions.
    pub fn access_version_snapshot(&self) -> BTreeMap<Vec<u8>, u64> {
        self.access_versions.clone()
    }

    /// Get the current access epoch counter.
    pub fn access_epoch(&self) -> u64 {
        self.access_epoch
    }

    /// Validate that an access snapshot is still consistent with current versions.
    pub fn validate_access_snapshot(
        &self,
        snapshot: &BTreeMap<Vec<u8>, u64>,
        access: &StateAccessSet,
    ) -> bool {
        access.reads.iter().chain(access.writes.iter()).all(|key| {
            snapshot.get(key).copied().unwrap_or(0)
                == self.access_versions.get(key).copied().unwrap_or(0)
        })
    }

    /// Bump the monotonic version counters for keys written by the access set.
    pub(crate) fn advance_access_versions(&mut self, access: &StateAccessSet) -> Result<()> {
        self.advance_access_versions_for_keys(access.writes.iter().cloned())
    }

    /// Bump the monotonic version counters for an explicit key iterator.
    ///
    /// Equivalent to building a write-only `StateAccessSet`, but batch fast
    /// paths can pass the keys they already collected without cloning each
    /// key into another wrapper set.
    pub fn advance_access_versions_for_keys<I>(&mut self, keys: I) -> Result<()>
    where
        I: IntoIterator<Item = Vec<u8>>,
    {
        // The ordered persistence delta is also the deduplication set. Using a
        // `BTreeSet` first doubled the 40k-key sort/insert work on the owned
        // batch hot path; collecting directly into the batch keeps one tree.
        let mut batch: BTreeMap<Vec<u8>, u64> = keys.into_iter().map(|key| (key, 0)).collect();
        if batch.is_empty() {
            return Ok(());
        }
        let epoch = self.access_epoch.checked_add(1).context("State access epoch overflow")?;
        self.access_epoch = epoch;

        for (key, next) in batch.iter_mut() {
            let current = self.access_versions.get(key.as_slice()).copied().unwrap_or(0);
            let v = current.checked_add(1).context("State access version overflow")?;
            *next = v;
            if let Some(slot) = self.access_versions.get_mut(key.as_slice()) {
                *slot = v;
            } else {
                self.access_versions.insert(key.clone(), v);
            }
        }

        // Persist one ordered delta blob per batch instead of one overlay
        // entry per state key. Restart recovery replays batches in epoch order,
        // so the same versions are restored without amplifying the overlay/root
        // hot path.
        let mut batch_key = ACCESS_VERSION_BATCH_PREFIX.to_vec();
        batch_key.extend_from_slice(&epoch.to_be_bytes());
        // These are derived `runtime:` bookkeeping keys. Writing them must not
        // invalidate the object-derived supply inventory: conservation-proof
        // batches rely on carrying that inventory across this version bump.
        self.save_internal_without_index_invalidation(&batch_key, &batch)?;
        self.save_internal_without_index_invalidation(ACCESS_EPOCH_KEY, &epoch)?;
        Ok(())
    }
}
