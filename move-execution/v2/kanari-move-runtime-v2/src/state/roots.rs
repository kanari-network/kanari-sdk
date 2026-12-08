// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::BTreeMap;

impl StateManager {
    /// SMT persistence removed from runtime-v2; keep API as no-op.
    pub fn validate_smt_consistency(&self) -> Result<()> {
        Ok(())
    }

    /// SMT persistence removed from runtime-v2; keep API as no-op.
    pub fn smt_diagnostics(&self, audit: bool) -> Result<SmtDiagnostics> {
        let root = self.try_compute_state_root()?;
        let effective_root = hex::encode(&root);
        let runtime_schema_version =
            self.store.load::<u32>(RUNTIME_STATE_SCHEMA_KEY).unwrap_or(None);
        let overlay_entries = self.overlay.len();
        let overlay_updates = self.overlay.values().filter(|v| v.is_some()).count();
        let overlay_deletes = overlay_entries.saturating_sub(overlay_updates);
        let canonical_membership_changed = self.overlay.iter().any(|(key, value)| {
            (key == b"object_index"
                || key == b"module_index"
                || key == PACKAGE_INDEX_KEY
                || key.starts_with(b"object:")
                || key.starts_with(b"module:"))
                && (value.is_some() || self.store_has_persisted_key(key))
        });
        Ok(SmtDiagnostics {
            enabled: false,
            persisted_root: None,
            effective_root,
            overlay_entries,
            overlay_updates,
            overlay_deletes,
            canonical_membership_changed,
            runtime_schema_version,
            expected_runtime_schema_version: RUNTIME_STATE_SCHEMA_VERSION,
            audit_requested: audit,
            audit_performed: false,
            persisted_leaf_count: None,
            consistent: None,
            consistency_error: None,
        })
    }

    /// Check if the store has a persisted value for the given key.
    fn store_has_persisted_key(&self, key: &[u8]) -> bool {
        self.store.load_raw(key).ok().flatten().is_some()
    }

    /// Compute SMT state root from the full canonical state view.
    pub fn try_compute_state_root(&self) -> Result<Vec<u8>> {
        if self.overlay.is_empty() {
            let mut entries =
                self.store.logical_entries().context("Failed to read canonical state entries")?;
            Self::retain_canonical_state_root_entries_vec(&mut entries)?;
            return Ok(smt::compute_sparse_root(&entries).to_vec());
        }

        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = self
            .store
            .logical_entries()
            .context("Failed to read canonical state entries")?
            .into_iter()
            .collect();

        for (key, val_opt) in self.overlay.iter() {
            if let Some(val) = val_opt {
                entries.insert(key.clone(), val.clone());
            } else {
                entries.remove(key.as_slice());
            }
        }
        Self::retain_canonical_state_root_entries(&mut entries)?;

        Ok(smt::compute_sparse_root(&entries.into_iter().collect::<Vec<_>>()).to_vec())
    }

    /// Compute SMT state root from the full canonical state view, and return any precomputed SMT changes.
    pub fn try_compute_state_root_with_smt_changes(
        &self,
    ) -> Result<(Vec<u8>, Option<PrecomputedSmtChanges>)> {
        Ok((self.try_compute_state_root()?, None))
    }

    /// Compute SMT state root from the full canonical state view.
    pub fn compute_state_root(&self) -> Vec<u8> {
        self.try_compute_state_root().invariant("state root must be computable")
    }

    /// Return a stable snapshot of canonical state-root entries.
    pub fn try_canonical_state_snapshot(&self) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = self
            .store
            .logical_entries()
            .context("Failed to read canonical state entries")?
            .into_iter()
            .collect();

        if !self.overlay.is_empty() {
            for (key, val_opt) in self.overlay.iter() {
                if let Some(val) = val_opt {
                    entries.insert(key.clone(), val.clone());
                } else {
                    entries.remove(key.as_slice());
                }
            }
        }
        Self::retain_canonical_state_root_entries(&mut entries)?;
        Ok(entries)
    }

    /// Return a stable snapshot of canonical state-root entries.
    pub fn canonical_state_snapshot(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.try_canonical_state_snapshot().invariant("state snapshot must be readable")
    }

    /// Return the number of owners in the canonical state.
    pub fn try_owner_count(&self) -> Result<usize> {
        let owners = self.load_owner_index_ids()?;
        Ok(owners.len())
    }

    // Return the number of owners in the canonical state.
    pub fn owner_count(&self) -> usize {
        self.try_owner_count().invariant("owner count index must be readable")
    }
}
