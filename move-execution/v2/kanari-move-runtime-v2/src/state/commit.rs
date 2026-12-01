// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Committing the overlay to persistent storage with SMT updates.

use super::*;

impl StateManager {
    /// Raw checkpoint metadata is normally disjoint from canonical objects. If a
    /// caller ever supplies a raw change that can alter the supply inventory,
    /// drop the cached view instead of validating against stale object bytes.
    fn raw_changes_affect_supply_inventory(
        updates: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> bool {
        fn supply_key(key: &[u8]) -> bool {
            key == b"object_index"
                || key == b"module_index"
                || key == PACKAGE_INDEX_KEY
                || key.starts_with(b"object:")
                || key.starts_with(b"module:")
                || key.starts_with(b"resource:")
                || key.starts_with(b"df:")
                || key.starts_with(b"system:")
        }
        updates.iter().any(|(key, _)| supply_key(key)) || deletes.iter().any(|key| supply_key(key))
    }

    /// Commit pending overlay changes to the persistent store and update SMT
    pub fn commit(&mut self) -> Result<()> {
        self.commit_with_raw_updates(Vec::new())
    }

    /// Commit canonical state together with durable metadata owned by the caller.
    /// The extra records share the same RocksDB write batch as the state overlay.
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
        if Self::raw_changes_affect_supply_inventory(&updates, &deletes) {
            self.invalidate_supply_inventory_cache();
        }
        // Batched derived-index writes must reach the overlay before any root or
        // durability work observes it.
        self.flush_index_updates()?;
        // Derive SMT deltas before writing the overlay so index transitions can
        // compare old persisted membership with the new overlay membership.
        let smt_changes = if self.smt.is_some() {
            match precomputed_smt_changes {
                Some(changes) => Some(changes),
                None => {
                    let (updates, deletes) = self.smt_changes_from_overlay()?;
                    let node_overlay = if let Some(smt) = &self.smt {
                        if let Some(root) = verified_root {
                            let (computed_root, overlay) =
                                smt.root_hash_with_changes_and_overlay(&updates, &deletes)?;
                            ensure!(
                                computed_root == root,
                                "verified SMT root mismatch while precomputing node overlay"
                            );
                            overlay
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    };
                    Some((updates, deletes, node_overlay))
                }
            }
        } else {
            None
        };

        // Move the overlay into the write batch. All derived views above have
        // already inspected it, so cloning 100k values here is unnecessary.
        for (key, val_opt) in std::mem::take(std::sync::Arc::make_mut(&mut self.overlay)) {
            if let Some(val) = val_opt {
                updates.push((key, val));
            } else {
                deletes.push(key);
            }
        }

        // Update SMT if available
        if let (Some(smt), Some((smt_updates, smt_deletes, node_overlay))) =
            (&self.smt, smt_changes)
        {
            if let (Some(root), Some(db)) = (verified_root, self.store.get_db())
                && !node_overlay.is_empty()
            {
                let mut batch = WriteBatch::default();
                self.store.stage_raw_changes_in_batch(&mut batch, &updates, &deletes)?;
                smt.stage_changes_with_precomputed_overlay(
                    &mut batch,
                    &smt_updates,
                    &smt_deletes,
                    root,
                    &node_overlay,
                )?;
                db.write(batch)?;
                smt.apply_precomputed_node_overlay(node_overlay);
                std::sync::Arc::make_mut(&mut self.overlay).clear();
                return Ok(());
            }

            self.store.apply_raw_changes_owned(updates, deletes)?;
            let update_result = (|| -> Result<()> {
                if let Some(root) = verified_root {
                    if node_overlay.is_empty() {
                        smt.apply_changes_with_root(&smt_updates, &smt_deletes, root)?;
                    } else {
                        smt.apply_changes_with_precomputed_overlay(
                            &smt_updates,
                            &smt_deletes,
                            root,
                            node_overlay,
                        )?;
                    }
                } else if !smt_deletes.is_empty() {
                    smt.delete(&smt_deletes)?;
                    if !smt_updates.is_empty() {
                        smt.insert(&smt_updates)?;
                    }
                } else if !smt_updates.is_empty() {
                    smt.insert(&smt_updates)?;
                }
                Ok(())
            })();
            if let Err(update_error) = update_result {
                // Canonical state has already committed. Rebuild the SMT from
                // canonical leaves so callers never observe a split-brain root.
                self.sync_persisted_smt().with_context(|| {
                    format!("SMT delta update failed ({update_error}); full rebuild also failed")
                })?;
            }
        } else {
            self.store.apply_raw_changes_owned(updates, deletes)?;
        }

        std::sync::Arc::make_mut(&mut self.overlay).clear();
        Ok(())
    }
}
