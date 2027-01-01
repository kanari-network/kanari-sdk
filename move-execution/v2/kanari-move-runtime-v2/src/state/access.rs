// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Overlay key-value access and monotonic access versions.

use super::{BTreeMap, Context, DeserializeOwned, Result, Serialize, StateAccessSet, StateManager};

impl StateManager {
    /// Overlay entries for one immutable object version: the versioned
    /// history entry plus the latest-version pointer, in the storage layer's
    /// single spellings. This is the only way object records enter the
    /// overlay; the legacy `object:<id>` key is no longer written.
    pub(crate) fn object_overlay_entries(
        stored: &crate::storage::object_storage::StoredObject,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let id = crate::common::ids::canonical_object_id(&stored.id)
            .unwrap_or_else(|| stored.id.clone());
        Ok(vec![
            (
                crate::common::keys::object_versioned_key(&id, stored.version),
                bcs::to_bytes(stored)?,
            ),
            (crate::common::keys::object_latest_key(&id), bcs::to_bytes(&stored.version)?),
        ])
    }

    /// Write one object record (versioned entry + latest pointer) into the
    /// pending overlay, exactly like [`Self::save_internal`] but under the
    /// versioned key family.
    pub(crate) fn save_object_record(
        &mut self,
        stored: &crate::storage::object_storage::StoredObject,
    ) -> Result<()> {
        let entries = Self::object_overlay_entries(stored)?;
        let overlay = std::sync::Arc::make_mut(&mut self.overlay);
        for (key, bytes) in entries {
            overlay.insert(key, Some(bytes));
        }
        self.invalidate_supply_inventory_cache();
        Ok(())
    }

    /// Tombstone an object's latest pointer in the pending overlay. The
    /// immutable versioned entry is retained as history; pointer-first
    /// readers observe the object as absent.
    pub(crate) fn delete_object_overlay(&mut self, object_id: &str) {
        let id = crate::common::ids::canonical_object_id(object_id)
            .unwrap_or_else(|| object_id.to_string());
        let overlay = std::sync::Arc::make_mut(&mut self.overlay);
        overlay.insert(crate::common::keys::object_latest_key(&id), None);
        self.invalidate_supply_inventory_cache();
    }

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
        if self.index_cache.contains_key(key) {
            std::sync::Arc::make_mut(&mut self.index_cache).remove(key);
        }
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
        // A staged framework upgrade is the effective module view even before
        // the checkpoint folds it into the overlay.
        let vm_state = crate::storage::move_vm_state::MoveVMState::new(self.store.clone());
        if let Some(staged) = vm_state.pending_framework_entry(key)? {
            return match staged {
                Some(bytes) => Ok(Some(bcs::from_bytes(&bytes)?)),
                None => Ok(None),
            };
        }
        Ok(self.store.load(key)?)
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
    /// key into another wrapper set. Counters are execution-local snapshot
    /// bookkeeping and are never persisted: no speculative incarnation
    /// survives a restart, so a fresh process correctly starts at epoch 0.
    ///
    /// # Errors
    ///
    /// Returns an error if the access epoch or any per-key version counter
    /// would overflow.
    pub fn advance_access_versions_for_keys<I>(&mut self, keys: I) -> Result<()>
    where
        I: IntoIterator<Item = Vec<u8>>,
    {
        let mut batch_keys: Vec<Vec<u8>> = keys.into_iter().collect();
        // Deterministic application order for the counters below. The
        // comparator is a total order over keys, so parallel sorting
        // yields the identical sequence (duplicates are adjacent either
        // way and removed by the dedup that follows).
        use rayon::prelude::*;
        batch_keys.par_sort_unstable_by(|a, b| kanari_types::bcs_codec::serialized_key_cmp(a, b));
        batch_keys.dedup();

        self.advance_access_versions_for_unique_keys(batch_keys)
    }

    /// Bump version counters for keys the caller has already proven unique
    /// within this batch (for example behind the owned fast paths' duplicate
    /// check). Skips the sort/dedup pass of
    /// [`Self::advance_access_versions_for_keys`]; per-key increments are
    /// independent, so application order cannot change the resulting
    /// counters.
    pub(crate) fn advance_access_versions_for_unique_keys(
        &mut self,
        keys: Vec<Vec<u8>>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let epoch = self.access_epoch.checked_add(1).context("State access epoch overflow")?;
        self.access_epoch = epoch;

        let versions = std::sync::Arc::make_mut(&mut self.access_versions);
        for key in keys {
            if let Some(slot) = versions.get_mut(key.as_slice()) {
                *slot = slot.checked_add(1).context("State access version overflow")?;
            } else {
                versions.insert(key, 1);
            }
        }
        Ok(())
    }
}
