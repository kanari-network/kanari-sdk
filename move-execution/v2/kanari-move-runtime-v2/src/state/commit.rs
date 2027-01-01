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
    /// Seed one exact-version object record through the guarded commit path.
    /// Used only for fixture/bootstrap preload (not consensus execution).
    #[allow(dead_code)] // used by bootstrap/test API; kept crate-private.
    pub(crate) fn commit_seeded_object(
        &mut self,
        obj: &mut kanari_storage::object_storage::StoredObject,
    ) -> Result<()> {
        obj.normalize_owner();
        let id = crate::common::ids::canonical_object_id(&obj.id)
            .ok_or_else(|| anyhow::anyhow!("invalid object id: {}", obj.id))?;
        obj.id = id.clone();
        // Never move a latest pointer backwards.
        if let Some(current) =
            self.store.load::<u64>(&crate::common::keys::object_latest_key(&id))?
            && obj.version < current
        {
            anyhow::bail!(
                "Refusing to seed older object version for {id}: current={current}, seed={}",
                obj.version
            );
        }
        let versioned_key = crate::common::keys::object_versioned_key(&id, obj.version);
        let blob = bcs::to_bytes(obj)?;
        let pointer = bcs::to_bytes(&obj.version)?;
        self.commit_with_raw_changes(
            vec![(versioned_key, blob), (crate::common::keys::object_latest_key(&id), pointer)],
            Vec::new(),
        )
    }

    /// Commit state overlay together with caller-owned metadata/raw records.
    /// StateManager-owned guarded commit (single atomic+synced batch). Callers
    /// must not use this to bypass object changeset validation for runtime
    /// execution; runtime object writes go through apply_changeset+commit.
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
        let started = std::time::Instant::now();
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

        let prune_candidates = Self::collect_versioned_prune_candidates(&updates, &deletes);

        // Fail-closed: a latest pointer must never name a missing versioned
        // blob. Catch pointer/blob divergence at commit time (before write)
        // instead of surfacing as a corrupted store later.
        {
            let update_keys: std::collections::BTreeSet<&[u8]> =
                updates.iter().map(|(k, _)| k.as_slice()).collect();
            let delete_keys: std::collections::BTreeSet<&[u8]> =
                deletes.iter().map(|k| k.as_slice()).collect();
            for (key, value) in &updates {
                let Some(id) = kanari_storage::keys::parse_object_latest_key(key) else {
                    continue;
                };
                let version: u64 = bcs::from_bytes(value).map_err(|e| {
                    anyhow::anyhow!("Malformed latest pointer for {id} during commit: {e}")
                })?;
                let vkey = kanari_storage::keys::object_versioned_key(&id, version);
                if delete_keys.contains(vkey.as_slice()) {
                    crate::metrics::commit_guard_reject_total().inc();
                    anyhow::bail!(
                        "Refusing to commit: latest pointer for {id} names version {version} being deleted"
                    );
                }
                if !update_keys.contains(vkey.as_slice()) {
                    let exists = self.store.load_raw(&vkey)?.is_some();
                    if !exists {
                        crate::metrics::commit_guard_reject_total().inc();
                    }
                    anyhow::ensure!(
                        exists,
                        "Refusing to commit: latest pointer for {id} names missing version {version}"
                    );
                }
            }
        }

        let post_write_checks: Vec<(String, u64, Vec<u8>)> = updates
            .iter()
            .filter_map(|(key, value)| {
                let id = kanari_storage::keys::parse_object_latest_key(key)?;
                let version: u64 = bcs::from_bytes(value).ok()?;
                let vkey = kanari_storage::keys::object_versioned_key(&id, version);
                Some((id, version, vkey))
            })
            .collect();

        if sync {
            self.store.apply_raw_changes_owned_synced(updates, deletes)?;
        } else {
            self.store.apply_raw_changes_owned(updates, deletes)?;
        }

        // Post-write verification: every latest pointer we just committed must
        // resolve to a readable versioned blob. Catches routing/scan/write
        // anomalies that the pre-commit guard cannot observe.
        for (id, version, vkey) in &post_write_checks {
            let exists = self.store.load_raw(vkey)?.is_some();
            if !exists {
                crate::metrics::commit_guard_reject_total().inc();
            }
            anyhow::ensure!(
                exists,
                "Post-commit invariant broken: latest pointer for {id} names missing version {version} (blob not readable after atomic write)"
            );
        }
        std::sync::Arc::make_mut(&mut self.overlay).clear();
        // Automatic retention policy for objects touched by this commit.
        // Deleted objects have no pointer left: their history is pruned too.
        let mut pruned_versions: u64 = 0;
        for id in &prune_candidates {
            pruned_versions = pruned_versions.saturating_add(
                self.store.prune_object_versions(id, OBJECT_HISTORY_KEEP_HISTORY)? as u64,
            );
        }
        if pruned_versions > 0 {
            crate::metrics::pruned_object_versions_total().inc_by(pruned_versions);
        }
        crate::metrics::commits_total().inc();
        crate::metrics::commit_seconds().observe(started.elapsed().as_secs_f64());
        Ok(())
    }
}

/// Retention policy (in code, no env config): after commit, keep the
/// latest version plus the newest predecessor of each touched object, so
/// `read_object_at_version` for the immediate predecessor (audit/recent
/// history) keeps working while older history is pruned.
const OBJECT_HISTORY_KEEP_HISTORY: usize = 1;

impl super::StateManager {
    fn collect_versioned_prune_candidates(
        updates: &[(Vec<u8>, Vec<u8>)],
        deletes: &[Vec<u8>],
    ) -> Vec<String> {
        let mut ids = std::collections::BTreeSet::new();
        let mut push = |key: &[u8]| {
            let id = kanari_storage::keys::parse_object_latest_key(key).or_else(|| {
                kanari_storage::keys::parse_object_versioned_key(key).map(|(id, _)| id)
            })?;
            ids.insert(id);
            Some(())
        };
        for (k, _) in updates {
            let _ = push(k);
        }
        for k in deletes {
            let _ = push(k);
        }
        ids.into_iter().collect()
    }

    /// GC/prune old object versions store-wide in a single scan (including
    /// history orphaned by deleted objects). Keeps latest + policy history.
    pub fn prune_object_history_gc(&self) -> Result<usize> {
        self.store.prune_all_object_versions(OBJECT_HISTORY_KEEP_HISTORY)
    }
}
