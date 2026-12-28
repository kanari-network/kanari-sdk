// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{MODULE_INDEX_KEY, OBJECT_INDEX_KEY, PACKAGE_INDEX_KEY, Result, StateManager};
use kanari_storage::keys::{MODULE_KEY_PREFIX, OBJECT_KEY_PREFIX, SYSTEM_KEY_PREFIX};

impl StateManager {
    /// Raw checkpoint metadata is normally disjoint from canonical objects. If a
    /// caller ever supplies a raw change that can alter the supply inventory,
    /// drop the cached view instead of validating against stale object bytes.
    fn raw_changes_affect_supply_inventory(
        updates: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> bool {
        fn supply_key(key: &[u8]) -> bool {
            key == OBJECT_INDEX_KEY
                || key == MODULE_INDEX_KEY
                || key == PACKAGE_INDEX_KEY
                || key.starts_with(OBJECT_KEY_PREFIX)
                || key.starts_with(MODULE_KEY_PREFIX)
                || key.starts_with(SYSTEM_KEY_PREFIX)
        }
        updates.iter().any(|(key, _)| supply_key(key)) || deletes.iter().any(|key| supply_key(key))
    }

    /// Commit pending overlay changes to the persistent store and update SMT
    pub fn commit(&mut self) -> Result<()> {
        self.commit_with_raw_updates(Vec::new())
    }

    /// Commit canonical state together with durable metadata owned by the caller.
    /// The extra records share the same `RocksDB` write batch as the state overlay.
    pub fn commit_with_raw_update(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
        self.commit_with_raw_updates(vec![(key, value)])
    }

    /// Commit raw changes (state overlay + caller-owned metadata records).
    ///
    /// The caller must have verified any canonical root it cares about before
    /// committing: this function performs no root computation. The batch is
    /// fsynced before returning: an acknowledged checkpoint commit must
    /// survive power loss.
    pub fn commit_with_raw_changes(
        &mut self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
        deletes: Vec<Vec<u8>>,
    ) -> Result<()> {
        self.commit_with_raw_updates_and_root(updates, deletes, None, true)
    }

    pub(crate) fn commit_with_raw_updates(
        &mut self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<()> {
        self.commit_with_raw_updates_and_root(updates, Vec::new(), None, false)
    }

    pub(crate) fn commit_with_raw_updates_and_root(
        &mut self,
        mut updates: Vec<(Vec<u8>, Vec<u8>)>,
        mut deletes: Vec<Vec<u8>>,
        verified_root: Option<[u8; 32]>,
        sync: bool,
    ) -> Result<()> {
        if let Some(expected) = verified_root {
            let computed = self.try_compute_state_root()?;
            anyhow::ensure!(
                computed.as_slice() == expected,
                "Refusing to commit: verified state root mismatch (computed {}, expected {})",
                hex::encode(computed),
                hex::encode(expected)
            );
        }
        if Self::raw_changes_affect_supply_inventory(&updates, &deletes) {
            self.invalidate_supply_inventory_cache();
        }
        // Batched derived-index writes must reach the overlay before any root or
        // durability work observes it.
        self.flush_index_updates()?;

        // Move the overlay into the write batch. Derived index entries are
        // memory-resident only: canonical objects are the sole persisted
        // authority and indexes rebuild from them (see
        // `expected_object_indexes`). Tombstones for index keys still
        // propagate so pre-existing persisted lists are purged.
        // Clone the pending entries into the batch instead of taking the
        // overlay first: a storage error must leave the pending state intact
        // for retry, not discard it into a failed write.
        {
            let pending = std::sync::Arc::make_mut(&mut self.overlay);
            for (key, val_opt) in pending.iter() {
                if let Some(val) = val_opt {
                    if !Self::is_object_derived_index_key(key) {
                        updates.push((key.clone(), val.clone()));
                    }
                } else {
                    deletes.push(key.clone());
                }
            }
        }

        if sync {
            self.store.apply_raw_changes_owned_synced(updates, deletes)?;
        } else {
            self.store.apply_raw_changes_owned(updates, deletes)?;
        }
        std::sync::Arc::make_mut(&mut self.overlay).clear();
        Ok(())
    }
}
