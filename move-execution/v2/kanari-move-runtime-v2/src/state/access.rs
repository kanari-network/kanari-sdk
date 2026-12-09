// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Overlay key-value access and monotonic access versions.

use super::{
    ACCESS_EPOCH_KEY, ACCESS_VERSION_BATCH_PREFIX, BTreeMap, Context, DeserializeOwned, Result,
    Serialize, StateAccessSet, StateManager,
};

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
    #[must_use]
    pub fn capture_access_versions(&self, access: &StateAccessSet) -> BTreeMap<Vec<u8>, u64> {
        access
            .reads
            .iter()
            .chain(access.writes.iter())
            .map(|key| (key.clone(), self.access_versions.get(key).copied().unwrap_or(0)))
            .collect()
    }

    /// Get a snapshot of the current access versions.
    #[must_use]
    pub fn access_version_snapshot(&self) -> BTreeMap<Vec<u8>, u64> {
        self.access_versions.iter().map(|(key, value)| (key.clone(), *value)).collect()
    }

    /// Get the current access epoch counter.
    #[must_use]
    pub const fn access_epoch(&self) -> u64 {
        self.access_epoch
    }

    /// Validate that an access snapshot is still consistent with current versions.
    #[must_use]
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
    ///
    /// # Errors
    ///
    /// Returns an error if the access epoch or any per-key version counter
    /// would overflow, if the version delta cannot be BCS-encoded, or if
    /// persisting the delta to the overlay fails.
    pub fn advance_access_versions_for_keys<I>(&mut self, keys: I) -> Result<()>
    where
        I: IntoIterator<Item = Vec<u8>>,
    {
        let mut batch_keys: Vec<Vec<u8>> = keys.into_iter().collect();
        if batch_keys.is_empty() {
            return Ok(());
        }
        batch_keys.sort_unstable();
        batch_keys.dedup();

        let epoch = self.access_epoch.checked_add(1).context("State access epoch overflow")?;
        self.access_epoch = epoch;

        let mut entries: Vec<(Vec<u8>, u64)> = Vec::with_capacity(batch_keys.len());
        {
            let versions = std::sync::Arc::make_mut(&mut self.access_versions);
            for key in batch_keys {
                let value = if let Some(slot) = versions.get_mut(key.as_slice()) {
                    *slot = slot.checked_add(1).context("State access version overflow")?;
                    *slot
                } else {
                    versions.insert(key.clone(), 1);
                    1
                };
                entries.push((key, value));
            }
        }
        // Canonical BCS map ordering + encoding live in kanari-types so core
        // and runtime share one implementation.
        let blob = kanari_types::bcs_codec::encode_u64_map_entries(&mut entries)?;

        // Persist one ordered delta blob per batch instead of one overlay
        // entry per state key. Restart recovery replays batches in epoch order,
        // so the same versions are restored without amplifying the overlay/root
        // hot path.
        let mut batch_key = ACCESS_VERSION_BATCH_PREFIX.to_vec();
        batch_key.extend_from_slice(&epoch.to_be_bytes());
        // These are derived `runtime:` bookkeeping keys. Writing them must not
        // invalidate the object-derived supply inventory: conservation-proof
        // batches rely on carrying that inventory across this version bump.
        std::sync::Arc::make_mut(&mut self.overlay).insert(batch_key, Some(blob));
        self.save_internal_without_index_invalidation(ACCESS_EPOCH_KEY, &epoch)?;
        Ok(())
    }
}
