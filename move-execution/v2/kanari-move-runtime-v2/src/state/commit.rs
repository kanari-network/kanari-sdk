// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    MODULE_INDEX_KEY, OBJECT_INDEX_KEY, PACKAGE_INDEX_KEY, PrecomputedSmtChanges, Result,
    StateManager,
};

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
                || key.starts_with(b"object:")
                || key.starts_with(b"module:")
                || key.starts_with(b"system:")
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

    /// Commit raw changes with a verified root and precomputed SMT changes.
    pub fn commit_with_raw_changes_verified_root_and_smt_changes(
        &mut self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
        deletes: Vec<Vec<u8>>,
        verified_root: &[u8],
        smt_changes: Option<PrecomputedSmtChanges>,
    ) -> Result<()> {
        let root = kanari_types::hash::bytes32_exact(verified_root, "Verified state root")?;
        self.commit_with_raw_updates_and_root(updates, deletes, Some(root), smt_changes)
    }

    pub(crate) fn commit_with_raw_updates(
        &mut self,
        updates: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<()> {
        self.commit_with_raw_updates_and_root(updates, Vec::new(), None, None)
    }

    pub(crate) fn commit_with_raw_updates_and_root(
        &mut self,
        mut updates: Vec<(Vec<u8>, Vec<u8>)>,
        mut deletes: Vec<Vec<u8>>,
        verified_root: Option<[u8; 32]>,
        precomputed_smt_changes: Option<PrecomputedSmtChanges>,
    ) -> Result<()> {
        let _ = (verified_root, precomputed_smt_changes);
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
        for (key, val_opt) in std::mem::take(std::sync::Arc::make_mut(&mut self.overlay)) {
            if let Some(val) = val_opt {
                if !Self::is_object_derived_index_key(&key) {
                    updates.push((key, val));
                }
            } else {
                deletes.push(key);
            }
        }

        self.store.apply_raw_changes_owned(updates, deletes)?;
        std::sync::Arc::make_mut(&mut self.overlay).clear();
        Ok(())
    }
}
